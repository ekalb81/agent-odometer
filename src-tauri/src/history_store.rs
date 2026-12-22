//! Durable, local session history.
//!
//! This is deliberately distinct from `scan_cache`: it keeps durable sessions
//! and append-only normalized token events even when transcript files move or
//! vanish. Full `Session` blobs are replaceable current materializations so a
//! growing transcript is not copied into an unbounded snapshot history. The
//! store has no application-version invalidation path and never removes a
//! session or token event during a scan.

use crate::model::{
    OptimizationFinding, OptimizationSummary, RangeTotals, RangeWindow, Session, SessionLifecycle,
    SourceAvailability, TierBucket, TokenHistoryPoint, TokenTotals, ToolDimensionMetrics, ToolKind,
    ToolMetrics, ToolObservation, ToolOrigin, ToolOutcome,
};
use crate::provider::{
    claude_code_provider_id, codex_provider_id, ProviderRegistry, ProviderSourceKind,
};
use crate::query_control::QueryControl;
use crate::scan_cache::{self, ScanCache};
use crate::scanner::SCAN_WRITE_BATCH_SIZE;
use anyhow::{anyhow, bail, Context, Result};
use chrono::TimeZone;
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[path = "history_lifecycle.rs"]
mod lifecycle;
pub use lifecycle::{
    AccountingCoverageProof, ExclusionCache, PurgePreview, PurgeResult, PurgedSource,
    RetentionPolicy, RetentionStatus,
};
#[path = "history_recovery.rs"]
mod recovery;
pub use recovery::{HistoryFailure, HistoryFailureKind, RecoveryReceipt};
#[path = "history_search.rs"]
mod search;
pub(crate) use search::RetainedSearchMessages;
#[path = "history_integrity.rs"]
mod integrity;
#[path = "history_plateau_projection.rs"]
mod plateau_projection;
#[path = "history_plateau_repair.rs"]
mod plateau_repair;
#[path = "history_workflow.rs"]
mod workflow;
#[path = "history_worktree_spend.rs"]
mod worktree_spend;
pub use integrity::AccountingIntegrityError;
pub(crate) use worktree_spend::{ProjectWorktreeSpend, WorktreeSpendGrouping};
#[path = "history_accounting_export.rs"]
pub mod accounting_export;

#[path = "history_curated.rs"]
pub mod curated;
#[path = "history_experiments.rs"]
pub mod experiments;
#[path = "history_organization.rs"]
mod organization;
pub use curated::{CuratedCase, CuratedContent, CuratedDataset, CuratedPreview, CuratedRequest};
pub use organization::{
    AnnotationEdit, AnnotationIdentity, HumanOutcome, OrganizationSummary, RecordBookmark,
    RecordBookmarkList, SavedSearch, SavedSearchDefinition, SessionAnnotation,
};

pub(crate) const SCHEMA_VERSION: i64 = 19;
const SNAPSHOT_FORMAT_VERSION: i64 = 2;
const PRIOR_CODEX_RESPONSE_SNAPSHOT_FORMAT: i64 = 3;
const CODEX_RESPONSE_SNAPSHOT_FORMAT: i64 = 4;
/// Rollup grain for the durable-ledger read path (#107): every hour bucket
/// is `floor(timestamp_ms / HOUR_MS)`, an integer that both Rust and the
/// migration's SQL use identically so the two never disagree on bucketing.
const HOUR_MS: i64 = 3_600_000;

// CROSS JOIN retains the session-first index access path. Both edge branches
// use a separate bounded seek, avoiding an OR that only indexes session_key.
const TOKEN_TOTALS_BY_PROVIDER_SQL: &str = "WITH usage AS (
    SELECT r.session_key, COALESCE(r.model, '') AS model, COALESCE(r.service_tier, '') AS service_tier, r.input_tokens, r.cached_input_tokens, r.output_tokens, r.reasoning_output_tokens, r.total_tokens, r.cache_creation_input_tokens, r.cache_creation_5m_input_tokens, r.cache_creation_1h_input_tokens
    FROM durable_sessions d CROSS JOIN rollup_token_totals r INDEXED BY rollup_token_totals_key_idx
    WHERE r.session_key = d.session_key AND r.hour_bucket BETWEEN ?1 AND ?2
    UNION ALL
    SELECT r.session_key, COALESCE(r.model, '') AS model, COALESCE(r.service_tier, '') AS service_tier, r.input_tokens, r.cached_input_tokens, r.output_tokens, r.reasoning_output_tokens, r.total_tokens, r.cache_creation_input_tokens, r.cache_creation_5m_input_tokens, r.cache_creation_1h_input_tokens
    FROM durable_sessions d CROSS JOIN durable_token_events r INDEXED BY durable_token_events_session_timestamp_idx
    WHERE r.session_key = d.session_key AND r.timestamp_ms BETWEEN ?3 AND ?4
    UNION ALL
    SELECT r.session_key, COALESCE(r.model, '') AS model, COALESCE(r.service_tier, '') AS service_tier, r.input_tokens, r.cached_input_tokens, r.output_tokens, r.reasoning_output_tokens, r.total_tokens, r.cache_creation_input_tokens, r.cache_creation_5m_input_tokens, r.cache_creation_1h_input_tokens
    FROM durable_sessions d CROSS JOIN durable_token_events r INDEXED BY durable_token_events_session_timestamp_idx
    WHERE r.session_key = d.session_key AND r.timestamp_ms BETWEEN ?5 AND ?6
) SELECT CASE WHEN instr(session_key, ':') > 1 AND instr(session_key, ':') < length(session_key) THEN substr(session_key, 1, instr(session_key, ':') - 1) ELSE 'unknown' END AS provider,
    model, service_tier, SUM(input_tokens), SUM(cached_input_tokens), SUM(output_tokens), SUM(reasoning_output_tokens), SUM(total_tokens), SUM(cache_creation_input_tokens), SUM(cache_creation_5m_input_tokens), SUM(cache_creation_1h_input_tokens)
FROM usage GROUP BY provider, model, service_tier ORDER BY provider, model, service_tier";

/// Caps how large the WAL is left *after* any checkpoint completes —
/// ordinary auto-checkpoints, not just [`HistoryStore::vacuum`]'s explicit
/// one (issue #167). SQLite's default (`-1`, "never shrink") means a WAL
/// that grows once, for any reason, stays at that peak file size
/// indefinitely: `journal_size_limit` only truncates the file the next time
/// a checkpoint completes, it does not cap growth *during* one large
/// transaction, so it is a general backstop, not a substitute for
/// `vacuum()`'s own checkpoint. 64 MiB is comfortably above the ~4 MB
/// default auto-checkpoint threshold (1,000 pages), so ordinary write
/// bursts do not thrash truncation, while keeping worst-case idle WAL size
/// two orders of magnitude below the multi-GB growth issue #167 reports.
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// One path at which an archived transcript has been observed. Paths are
/// availability observations, not logical-session identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub path: String,
    pub present: bool,
    pub first_seen_at_ms: i64,
    pub last_seen_at_ms: i64,
}

/// Result of [`HistoryStore::observe_bulk`]: like [`StoredSession`] plus
/// [`Option<StoredSession>`] for a displaced in-place replacement, plus
/// whether this call deferred rollup maintenance for the session it wrote
/// (issue #132). `rollups_deferred` is true exactly when this call changed
/// the session's durable facts (a real snapshot change, not a no-op observe
/// of unchanged data) without also updating `rollup_*` for it — the caller
/// must treat that session's ledger-backed range aggregation as untrustworthy
/// until [`HistoryStore::rebuild_rollups_if_stale`] runs.
#[derive(Debug, Clone)]
pub struct BulkObserveOutcome {
    pub stored: StoredSession,
    pub displaced: Option<StoredSession>,
    pub rollups_deferred: bool,
}

/// Shape of one [`HistoryStore::load_sessions_with_stats`] pass (issue #139):
/// session count alone conflates "more sessions" with "bigger sessions" as an
/// explanation for hydration cost. Recording deserialized bytes alongside
/// count lets a recording tell them apart instead of inferring it from a
/// version-over-version session-count delta.
#[derive(Debug, Clone, Copy, Default)]
pub struct HydrationStats {
    pub sessions: usize,
    pub bytes: u64,
}

/// Corpus-wide evidence for issue #162's rebuild: v0.8.14 shipped #153's
/// rate-limit point collapsing, but a field recording showed it landing on
/// only 92 of 4,530 sessions in one run — the other 4,438 keep their
/// pre-#153 uncollapsed `rate_limits_history`, forever, because nothing ever
/// re-parses an already-archived session on its own. This is the "did it
/// actually work" measurement a rebuild reports before and after itself,
/// rather than trusting the parser's own claim.
///
/// `rate_limit_points` requires walking every session's parsed content once
/// ([`HistoryStore::stream_sessions`]) since — unlike token/tool/finding
/// events — `rate_limits_history` is not normalized into its own fact table,
/// so there is no SQL aggregate that can answer it directly. `stream_sessions`
/// keeps that walk at O(one-session) resident at a time, the same discipline
/// [`crate::store::AppState::hydrate_history`] already relies on for a real
/// corpus. `session_json_bytes` needs no deserialization at all: it is a
/// single `SUM(LENGTH())` over the stored blob column.
#[derive(Debug, Clone, Copy, Default)]
pub struct RebuildEvidence {
    pub sessions: usize,
    pub rate_limit_points: usize,
    pub session_json_bytes: u64,
}

/// Result of [`HistoryStore::rebuild_from_transcripts`]: how many of the
/// sessions it considered were actually re-parsed versus skipped (missing
/// transcript, unrecognized provider, or a parse failure — all three keep
/// the session's existing stored snapshot rather than losing it), whether it
/// was cancelled partway, and the before/after evidence a caller reports as
/// proof the rebuild did what it claims.
#[derive(Debug, Clone)]
pub struct RebuildOutcome {
    pub sessions_considered: usize,
    pub sessions_reparsed: usize,
    pub sessions_missing_transcript: usize,
    pub sessions_failed: usize,
    pub cancelled: bool,
    pub before: RebuildEvidence,
    pub after: RebuildEvidence,
}

/// A materialized durable session together with source availability metadata.
#[derive(Debug, Clone)]
pub struct StoredSession {
    /// Durable internal key. It remains stable if a source moves.
    pub key: String,
    /// Provider/harness identity before collision disambiguation.
    pub identity_key: String,
    pub first_event_fingerprint: String,
    pub available: bool,
    /// True when more than one distinct transcript claims this provider ID.
    pub collision: bool,
    pub locations: Vec<SourceLocation>,
    pub session: Session,
}

/// A user-controlled project-identity overlay row (#41): an optional local
/// display-label alias, and/or a merge redirect folding this project's
/// sessions under another project. Both are reversible by deleting or
/// clearing this row; neither ever touches the auto-computed
/// `durable_sessions.project_*` columns or a source transcript.
/// Usage in one hour bucket (issue #48).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HourlyActivity {
    /// Milliseconds-since-epoch divided by 3,600,000 — the same bucketing
    /// the `rollup_*` tables already use.
    pub hour_bucket: i64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Distinct sessions active in this hour. A session spanning three
    /// hours counts once in each, which is what "active then" means.
    pub sessions: u64,
}

/// Sessions that appear to be the same underlying run recorded by more than
/// one tool (issue #40).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MirroredSessionGroup {
    /// The shared first-event fingerprint that matched them.
    pub fingerprint: String,
    /// The distinct providers involved, sorted. Always two or more — a
    /// single-provider group is the collision case, not a mirror.
    pub providers: Vec<String>,
    /// Every session key in the group.
    pub session_keys: Vec<String>,
}

/// One session's auto-computed project identity, as stored (issue #47).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProjectRow {
    pub session_key: String,
    /// `None` for a session with no working directory, which is a real
    /// state — not every session belongs to a project.
    pub project_key: Option<String>,
    pub label: Option<String>,
    pub provenance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectOverrideRow {
    pub project_key: String,
    pub display_label: Option<String>,
    pub canonical_project_key: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryStats {
    pub sessions: usize,
    pub available_sessions: usize,
    pub locations: usize,
    pub token_events: usize,
    pub collisions: usize,
}

#[derive(Debug)]
pub struct CategorySnapshot {
    pub session_key: String,
    pub harness: Option<crate::provider::ProviderId>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub last_event_at: chrono::DateTime<chrono::Utc>,
    pub category_totals: BTreeMap<crate::model::TaskCategory, crate::model::CategoryMetric>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProviderLedgerStats {
    pub provider: String,
    pub durable_sessions: u64,
    pub available_sessions: u64,
    pub collision_sessions: u64,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct IntegrationObservation {
    pub captured_at_ms: Option<i64>,
    pub snapshot_count: u64,
    pub token_from_ms: Option<i64>,
    pub token_to_ms: Option<i64>,
}

/// Durable archive database. Errors are deliberately surfaced to callers: a
/// failed archive must not quietly behave like a disposable cache.
pub struct HistoryStore {
    curated_previews: Mutex<Vec<curated::Pending>>,
    experiment_previews: Mutex<Vec<experiments::Pending>>,
    connection: Mutex<Connection>,
    exclusion_cache: Mutex<ExclusionCache>,
    query_control: Option<QueryControl>,
    /// Retained so aggregation can open dedicated read connections instead
    /// of serializing behind the writer mutex (WAL permits concurrent reads).
    path: PathBuf,
    /// `PRAGMA cache_size`/`PRAGMA mmap_size`, captured once at open time —
    /// this connection sets neither explicitly, so these are SQLite's
    /// compiled-in defaults (see `memory.rs`'s doc comment for why that
    /// matters to this app's memory investigation).
    pragmas: crate::memory::SqlitePragmaSnapshot,
}

enum QueryReader<'a> {
    Shared(std::sync::MutexGuard<'a, Connection>),
    Independent(Connection),
}

impl std::ops::Deref for QueryReader<'_> {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Shared(connection) => connection,
            Self::Independent(connection) => connection,
        }
    }
}

impl HistoryStore {
    /// The history archive is application data, deliberately separate from
    /// the versioned scan cache. Keeping it under the platform local-data
    /// directory makes its retention independent from transcript locations
    /// and from cache eviction.
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::data_local_dir()
            .or_else(dirs::data_dir)
            .ok_or_else(|| anyhow!("could not determine a local data directory"))?;
        Ok(base.join("agent-odometer").join("history-v1.sqlite3"))
    }

    pub fn open_default() -> Result<Self> {
        Self::open_default_with_progress(|_| {})
    }

    /// Like [`Self::open_default`], but reports migration progress through
    /// `on_progress` (#116). Opening the archive (including a chained
    /// migration over an existing install) can take seconds on a large
    /// corpus; the caller uses this to drive UI feedback and performance
    /// instrumentation while the archive is not yet ready, rather than
    /// blocking silently.
    pub fn open_default_with_progress(on_progress: impl FnMut(MigrationStepEvent)) -> Result<Self> {
        let path = Self::default_path()?;
        Self::open_with_progress(&path, on_progress)
    }

    /// Opens or creates the archive and applies durable, forward-only schema
    /// migrations. Nothing here is keyed to `CARGO_PKG_VERSION`.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_progress(path, |_| {})
    }

    /// Opens an existing, current ledger without migrations, recovery, or
    /// application-data writes. SQLite may create or update WAL coordination sidecars.
    pub fn open_read_only(path: &Path, control: QueryControl) -> Result<Self> {
        control.check()?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("could not open existing history ledger read-only")?;
        configure_query_reader(&connection, Some(&control))?;
        validate_query_ledger(&connection)?;
        let pragmas = crate::memory::query_sqlite_pragmas(&connection);
        Ok(Self {
            curated_previews: Mutex::new(Vec::new()),
            experiment_previews: Mutex::new(Vec::new()),
            connection: Mutex::new(connection),
            exclusion_cache: Mutex::new(ExclusionCache::at(path.to_path_buf())),
            query_control: Some(control),
            path: path.to_path_buf(),
            pragmas,
        })
    }

    pub fn check_query(&self) -> Result<()> {
        self.query_control
            .as_ref()
            .map_or(Ok(()), QueryControl::check)
    }

    pub fn check_query_rows(&self, count: usize) -> Result<()> {
        self.check_query()?;
        if self
            .query_control
            .as_ref()
            .is_some_and(|control| count > control.max_rows)
        {
            bail!("query row limit exceeded");
        }
        Ok(())
    }

    fn check_session_count(&self, connection: &Connection) -> Result<()> {
        if let Some(control) = &self.query_control {
            let count: i64 =
                connection.query_row("SELECT COUNT(*) FROM durable_sessions", [], |row| {
                    row.get(0)
                })?;
            if count > control.max_sessions as i64 {
                bail!("query session limit exceeded ({})", control.max_sessions);
            }
        }
        Ok(())
    }

    pub fn session_count(&self) -> Result<u64> {
        let connection = self.open_reader()?;
        Ok(connection
            .query_row("SELECT COUNT(*) FROM durable_sessions", [], |row| {
                row.get::<_, i64>(0)
            })?
            .try_into()?)
    }

    /// Projects categories without deserializing histories, turns, or prompts.
    /// The borrowed SQLite blob is visited once and never copied into a Session.
    pub fn stream_category_snapshots(
        &self,
        visit: impl FnMut(CategorySnapshot) -> Result<()>,
    ) -> Result<()> {
        self.stream_category_snapshots_in_range(None, None, visit)
    }

    pub(crate) fn stream_category_snapshots_in_range(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        mut visit: impl FnMut(CategorySnapshot) -> Result<()>,
    ) -> Result<()> {
        #[derive(serde::Deserialize)]
        struct Fields {
            started_at: chrono::DateTime<chrono::Utc>,
            last_event_at: chrono::DateTime<chrono::Utc>,
            #[serde(default)]
            category_totals: BTreeMap<crate::model::TaskCategory, crate::model::CategoryMetric>,
        }
        let (connection, control) = self.accounting_reader()?;
        let all_keys = self.accounting_keys_on(&connection, &control)?;
        self.bounded_snapshots_on(&connection, &all_keys)?;
        let unclassifiable: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM durable_sessions d LEFT JOIN session_snapshots s
             ON s.session_key=d.session_key AND s.version=d.current_snapshot_version
             WHERE s.session_key IS NULL OR julianday(json_extract(s.session_json,'$.started_at')) IS NULL
               OR julianday(json_extract(s.session_json,'$.last_event_at')) IS NULL)", [], |row| row.get(0),
        ).map_err(|_| AccountingIntegrityError::Unverified)?;
        if unclassifiable {
            return Err(AccountingIntegrityError::Unverified.into());
        }
        let mut selected = connection.prepare(
            "SELECT d.session_key FROM durable_sessions d JOIN session_snapshots s
             ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             WHERE (?1 IS NULL OR julianday(json_extract(s.session_json, '$.last_event_at')) >= julianday(?1))
               AND (?2 IS NULL OR julianday(json_extract(s.session_json, '$.started_at')) <= julianday(?2))
             ORDER BY d.session_key LIMIT ?3",
        )?;
        let keys: Vec<String> = selected
            .query_map(
                params![
                    from.map(|v| v.to_rfc3339()),
                    to.map(|v| v.to_rfc3339()),
                    control.max_sessions.saturating_add(1) as i64
                ],
                |row| row.get(0),
            )?
            .collect_bounded(Some(&control))?;
        drop(selected);
        // Category totals are cumulative for each interval-overlapping session,
        // rather than event-window deltas. Prove their entire accounting lifetime.
        self.prove_accounting_on(&connection, &keys, &[(None, None)], &control)?;
        self.prove_cumulative_on(&connection, &keys, &control)?;
        let selected_json = serde_json::to_string(&keys)?;
        let mut statement = connection.prepare("SELECT d.session_key, s.session_json FROM durable_sessions d LEFT JOIN session_snapshots s ON s.session_key = d.session_key AND s.version = d.current_snapshot_version WHERE d.session_key IN (SELECT value FROM json_each(?1)) ORDER BY d.session_key")?;
        let mut rows = statement.query([selected_json.as_str()])?;
        while let Some(row) = rows.next()? {
            control.check()?;
            control.consume_row()?;
            let session_key: String = row.get(0)?;
            let raw = row.get_ref(1)?.as_bytes()?;
            if raw.len() > 64 * 1024 * 1024 {
                bail!("query snapshot size limit exceeded (64 MiB)");
            }
            let fields: Fields =
                serde_json::from_slice(raw).context("invalid category snapshot")?;
            control.check()?;
            let harness = session_key
                .split_once(':')
                .and_then(|(provider, suffix)| (!suffix.is_empty()).then_some(provider))
                .and_then(|provider| crate::provider::ProviderId::new(provider).ok());
            visit(CategorySnapshot {
                harness,
                session_key,
                started_at: fields.started_at,
                last_event_at: fields.last_event_at,
                category_totals: fields.category_totals,
            })?;
        }
        Ok(())
    }

    /// Integration freshness and event coverage from ledger columns only.
    /// The observation marker is diagnostic metadata, not a resumable cursor
    /// or proof that the desktop scan has completed.
    pub fn integration_observation(&self) -> Result<IntegrationObservation> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        self.check_query()?;
        let (captured, snapshots): (Option<i64>, i64) = connection.query_row(
            "SELECT MAX(captured_at_ms), COUNT(*) FROM session_snapshots WHERE version IN (SELECT current_snapshot_version FROM durable_sessions WHERE durable_sessions.session_key = session_snapshots.session_key)",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (first, last) = connection.query_row(
            "SELECT MIN(timestamp_ms), MAX(timestamp_ms) FROM durable_token_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        self.check_query()?;
        Ok(IntegrationObservation {
            captured_at_ms: captured,
            snapshot_count: snapshots.try_into()?,
            token_from_ms: first,
            token_to_ms: last,
        })
    }

    /// Provider diagnostics from ledger columns only, never snapshot JSON.
    pub fn provider_stats(&self) -> Result<Vec<ProviderLedgerStats>> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        let mut statement = connection.prepare("SELECT CASE WHEN instr(d.session_key, ':') > 1 AND instr(d.session_key, ':') < length(d.session_key) THEN substr(d.session_key, 1, instr(d.session_key, ':') - 1) ELSE 'unknown' END AS provider, COUNT(*), SUM(EXISTS(SELECT 1 FROM source_locations l WHERE l.session_key = d.session_key AND l.present = 1)), SUM(d.collision) FROM durable_sessions d GROUP BY provider ORDER BY provider")?;
        let mut providers: BTreeMap<String, ProviderLedgerStats> = BTreeMap::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(control) = &self.query_control {
                control.consume_row()?;
            }
            let provider: String = row.get(0)?;
            providers.insert(
                provider.clone(),
                ProviderLedgerStats {
                    provider,
                    durable_sessions: row.get::<_, i64>(1)?.try_into()?,
                    available_sessions: row.get::<_, i64>(2)?.try_into()?,
                    collision_sessions: row.get::<_, i64>(3)?.try_into()?,
                    models: Vec::new(),
                },
            );
        }
        let mut statement = connection.prepare("SELECT DISTINCT CASE WHEN instr(session_key, ':') > 1 AND instr(session_key, ':') < length(session_key) THEN substr(session_key, 1, instr(session_key, ':') - 1) ELSE 'unknown' END AS provider, model FROM rollup_token_totals WHERE model != '' ORDER BY provider, model")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(control) = &self.query_control {
                control.consume_row()?;
            }
            let provider: String = row.get(0)?;
            if let Some(entry) = providers.get_mut(&provider) {
                entry.models.push(row.get(1)?);
            }
        }
        Ok(providers.into_values().collect())
    }

    /// Token-only exact window aggregation for a statusline. No snapshot, tool,
    /// or finding rows are read; complete hours and partial edges are disjoint.
    pub fn token_totals_by_provider(
        &self,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<BTreeMap<String, RangeTotals>> {
        if matches!((from, to), (Some(from), Some(to)) if from > to) {
            bail!("query end precedes start");
        }
        let (connection, control) = self.accounting_reader()?;
        let keys = self.accounting_keys_on(&connection, &control)?;
        self.prove_accounting_on(&connection, &keys, &[(from, to)], &control)?;
        let plan = plan_window(
            from.map(|v| v.timestamp_millis()),
            to.map(|v| v.timestamp_millis()),
        );
        let (first, last) = plan
            .full_buckets
            .map_or((None, None), |(a, b)| (Some(a), Some(b)));
        let first_edge = plan.edges.first().copied();
        let last_edge = plan.edges.get(1).copied();
        let mut statement = connection.prepare(TOKEN_TOTALS_BY_PROVIDER_SQL)?;
        let mut rows = statement.query(params![
            first,
            last,
            first_edge.map(|v| v.0),
            first_edge.map(|v| v.1),
            last_edge.map(|v| v.0),
            last_edge.map(|v| v.1)
        ])?;
        let mut out: BTreeMap<String, RangeTotals> = BTreeMap::new();
        while let Some(row) = rows.next()? {
            control.check()?;
            control.consume_row()?;
            let provider: String = row.get(0)?;
            let model: String = row.get(1)?;
            let tier: String = row.get(2)?;
            let tokens = TokenTotals {
                input_tokens: row.get::<_, i64>(3)?.try_into()?,
                cached_input_tokens: row.get::<_, i64>(4)?.try_into()?,
                output_tokens: row.get::<_, i64>(5)?.try_into()?,
                reasoning_output_tokens: row.get::<_, i64>(6)?.try_into()?,
                total_tokens: row.get::<_, i64>(7)?.try_into()?,
                cache_creation_input_tokens: row.get::<_, i64>(8)?.try_into()?,
                cache_creation_5m_input_tokens: row.get::<_, i64>(9)?.try_into()?,
                cache_creation_1h_input_tokens: row.get::<_, i64>(10)?.try_into()?,
            };
            let range = out.entry(provider).or_insert_with(|| RangeTotals {
                pricing: None,
                recorded_model_calls: None,
                tokens: TokenTotals::default(),
                buckets: Vec::new(),
                tool_metrics: ToolMetrics::default(),
                tool_metrics_by_model: BTreeMap::new(),
                optimization_findings_count: 0,
                optimization_summary: OptimizationSummary::default(),
                tool_dimensions: BTreeMap::new(),
            });
            range.tokens += &tokens;
            if !model.is_empty() {
                range.buckets.push(TierBucket {
                    model,
                    service_tier: sentinel_to_option(&tier),
                    tokens,
                });
            }
        }
        Ok(out)
    }

    /// Like [`Self::open`], but reports migration progress through
    /// `on_progress` (#116). See [`Self::open_default_with_progress`].
    pub fn open_with_progress(
        path: &Path,
        mut on_progress: impl FnMut(MigrationStepEvent),
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "could not create history-store directory {}",
                    parent.display()
                )
            })?;
        }
        let mut connection = Connection::open(path)
            .with_context(|| format!("could not open history store {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; \
             PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT_BYTES};"
        ))?;
        let pragmas = crate::memory::query_sqlite_pragmas(&connection);
        migrate(&mut connection, &mut on_progress)?;
        recovery::apply_marker(&mut connection, path)?;
        lifecycle::restore_exclusions(&mut connection, path)?;
        // Crash-safety net for issue #132's deferred-rollup bulk scan: a
        // process that was killed after a bulk `observe_bulk` write
        // committed facts but before the scan's completion rebuilt rollups
        // leaves `rollups_stale` set durably in `history_meta`. Checking it
        // here — before this store is ever handed to a caller — guarantees
        // no read can observe a rollup row that is missing or behind its
        // facts; it is a plain full-table rebuild, not a schema migration,
        // so it deliberately is not counted in `migration_step_count`.
        if rollups_are_stale(&connection)? {
            tracing::warn!(
                "durable history rollups were left stale by an interrupted scan; rebuilding \
                 before opening {}",
                path.display()
            );
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Deliberately the whole ledger, not the recorded deferred set
            // (issue #154): this is the crash-recovery path, reached when a
            // previous run died mid-scan, and the one case where what was
            // deferred cannot be trusted to be fully recorded.
            rebuild_rollups_in_transaction(&transaction, RollupScope::EntireLedger)?;
            clear_rollups_stale(&transaction)?;
            transaction.commit()?;
        }
        Ok(Self {
            curated_previews: Mutex::new(Vec::new()),
            experiment_previews: Mutex::new(Vec::new()),
            connection: Mutex::new(connection),
            exclusion_cache: Mutex::new(ExclusionCache::at(path.to_path_buf())),
            query_control: None,
            path: path.to_path_buf(),
            pragmas,
        })
    }

    /// `PRAGMA cache_size`/`PRAGMA mmap_size` captured when this connection
    /// was opened. See [`crate::memory::SqlitePragmaSnapshot`].
    pub fn pragma_snapshot(&self) -> crate::memory::SqlitePragmaSnapshot {
        self.pragmas
    }

    /// On-disk size of this database and the headroom of the volume holding
    /// it (issue #158). Sampled live rather than cached at open, because the
    /// interesting quantity is how it grows: a `stat` and a free-space query,
    /// never a database read, so this is safe to call at any point including
    /// while the writer mutex is held.
    pub fn database_footprint(&self) -> crate::memory::DatabaseFootprint {
        crate::memory::sample_database_footprint(&self.path)
    }

    /// Starts a generation used only to determine whether a *location* was
    /// seen. Finishing a scan can mark paths missing but never purges history.
    pub fn begin_scan(&self) -> Result<i64> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let generation: i64 = transaction.query_row(
            "INSERT INTO history_meta(key, value) VALUES('scan_generation', '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(history_meta.value AS INTEGER) + 1
             RETURNING CAST(value AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(generation)
    }

    /// Records a fully parsed session at `source_path`, reconciles it to its
    /// durable identity, and returns the materialized stored session.
    pub fn observe(
        &self,
        source_path: &Path,
        session: &Session,
        generation: i64,
    ) -> Result<StoredSession> {
        Ok(self
            .observe_with_displaced(source_path, session, generation)?
            .0)
    }

    /// Like [`Self::observe`], but also returns the previous logical session
    /// displaced from this exact source location (for an in-place transcript
    /// replacement/truncation). Callers can immediately publish its updated
    /// availability instead of leaving a stale Present projection until the
    /// next bulk scan.
    pub fn observe_with_displaced(
        &self,
        source_path: &Path,
        session: &Session,
        generation: i64,
    ) -> Result<(StoredSession, Option<StoredSession>)> {
        let (stored, displaced, _rollups_deferred) =
            self.observe_internal(source_path, session, generation, true)?;
        Ok((stored, displaced))
    }

    /// Bulk-scan variant of [`Self::observe_with_displaced`] (issue #132): the
    /// fact tables (`durable_token_events`, `durable_tool_events`,
    /// `durable_tool_dimension_events`, `durable_finding_events`) are written
    /// exactly as before, but the per-session `rollup_*` upserts are skipped.
    /// A bulk scan touches most of the corpus in one pass, so maintaining
    /// hour-bucket rollups session-by-session is pure overhead; the caller is
    /// expected to run [`Self::rebuild_rollups_if_stale`] once after the scan
    /// completes, which recomputes every `rollup_*` table from the fact
    /// tables with the same SQL `GROUP BY` the schema migrations use.
    ///
    /// A durable `rollups_stale` marker in `history_meta` is set, in the same
    /// transaction as the fact write, whenever this call actually changes a
    /// session's facts. That marker is checked on the next
    /// [`Self::open`]/[`Self::open_with_progress`], so a process that
    /// crashes mid-scan rebuilds rollups before ever serving a read from
    /// them, rather than silently under-reporting from stale/missing rollup
    /// rows.
    pub fn observe_bulk(
        &self,
        source_path: &Path,
        session: &Session,
        generation: i64,
    ) -> Result<BulkObserveOutcome> {
        let (stored, displaced, rollups_deferred) =
            self.observe_internal(source_path, session, generation, false)?;
        Ok(BulkObserveOutcome {
            stored,
            displaced,
            rollups_deferred,
        })
    }

    /// Shared implementation for [`Self::observe_with_displaced`] and
    /// [`Self::observe_bulk`]. `maintain_rollups` is true for every caller
    /// except the bulk-scan path; see [`Self::observe_bulk`]'s doc comment.
    /// Returns `(stored, displaced, rollups_deferred)`, where
    /// `rollups_deferred` is only ever true when `maintain_rollups` is false
    /// AND this call actually rewrote the session's facts.
    fn observe_internal(
        &self,
        source_path: &Path,
        session: &Session,
        generation: i64,
        maintain_rollups: bool,
    ) -> Result<(StoredSession, Option<StoredSession>, bool)> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (key, displaced_key, rollups_deferred) = observe_one_in_transaction(
            &transaction,
            source_path,
            session,
            generation,
            maintain_rollups,
        )?;
        transaction.commit()?;
        drop(connection);
        let current = self.load_one(&key)?;
        let displaced = displaced_key
            .map(|previous| self.load_one(&previous))
            .transpose()?;
        Ok((current, displaced, rollups_deferred))
    }

    /// Batched variant of [`Self::observe_bulk`] (issue #132): every item
    /// is written to the fact tables — with rollup maintenance deferred, the
    /// same as `observe_bulk` — inside **one** shared transaction instead of
    /// one transaction per session. This is the batching direction the issue
    /// names alongside deferred rollups: an isolated measurement of this
    /// store's write path (`diagnostic_probe_commit_count_vs_row_count`)
    /// found a single-row-per-transaction pattern costs ~160x a single
    /// transaction holding the same rows, dwarfing the row-count-dependent
    /// cost the deferred-rollup change alone reduces — WAL commit overhead,
    /// not statement volume, is what one flush amortizes across `items.len()`
    /// sessions.
    ///
    /// On any single item's error the whole transaction rolls back (nothing
    /// in this batch is partially persisted) and the error is returned;
    /// callers are expected to fall back to the single-item
    /// [`Self::observe_bulk`] to retry the batch one session at a time,
    /// preserving the same per-session failure isolation the non-batched
    /// path has always had (`AppState::reconcile_scanned_batch_if_current`
    /// is the only caller and does exactly this).
    pub fn observe_bulk_batch(
        &self,
        items: &[(&Path, &Session, i64)],
    ) -> Result<Vec<BulkObserveOutcome>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut written = Vec::with_capacity(items.len());
        for (source_path, session, generation) in items {
            written.push(observe_one_in_transaction(
                &transaction,
                source_path,
                session,
                *generation,
                false,
            )?);
        }
        transaction.commit()?;
        drop(connection);
        self.load_batch_outcomes(written)
    }

    /// Read-back half of [`Self::observe_bulk_batch`], split out so it can
    /// be exercised directly by a test with a synthetic `written` list
    /// (including a deliberately missing key) without needing to race the
    /// write half. Opens **one** reader connection and reuses it across
    /// every key, instead of a fresh `Connection` per `load_one` call
    /// (issue #182) — up to 2x `written.len()` connection opens per batch
    /// (main key plus an optional displaced key each), each also
    /// materializing another full `Session` copy, all while this runs right
    /// after the write transaction above.
    ///
    /// This deliberately does NOT reuse [`Self::load_many`] (issue #139):
    /// that helper is best-effort per key (a missing row is skipped with a
    /// warning, so its output can be shorter than its input), whereas every
    /// caller of this method zips its result 1:1 against
    /// `items`/`written` by position — a silently-shortened output would
    /// misalign every outcome after the missing key, not just drop the
    /// missing one. Preserving `load_one`'s "any missing/errored key fails
    /// the whole call" semantics keeps that alignment and keeps the
    /// caller's existing per-batch retry fallback (`observe_bulk`, one
    /// session at a time) triggering exactly when it did before.
    fn load_batch_outcomes(
        &self,
        written: Vec<(String, Option<String>, bool)>,
    ) -> Result<Vec<BulkObserveOutcome>> {
        let reader = self.open_reader()?;
        let mut outcomes = Vec::with_capacity(written.len());
        for (key, displaced_key, rollups_deferred) in written {
            let stored = load_one(&reader, &key)?;
            let displaced = displaced_key
                .map(|previous| load_one(&reader, &previous))
                .transpose()?;
            outcomes.push(BulkObserveOutcome {
                stored,
                displaced,
                rollups_deferred,
            });
        }
        Ok(outcomes)
    }

    /// True when a bulk scan deferred rollup maintenance ([`Self::observe_bulk`])
    /// and no [`Self::rebuild_rollups`] has run since. Checked on every
    /// [`Self::open`]/[`Self::open_with_progress`] as the crash-safety net
    /// for an interrupted scan (issue #132): the read path serves whole-hour
    /// buckets straight from `rollup_*`, so a stale/missing rollup row would
    /// otherwise silently under-report rather than fail.
    pub fn rollups_are_stale(&self) -> Result<bool> {
        let connection = self.connection()?;
        rollups_are_stale(&connection)
    }

    /// Recomputes every `rollup_*` table from the fact tables it is derived
    /// from, using the same SQL `GROUP BY` shape the schema migrations use to
    /// backfill rollups (see `migrate()`'s `v3_to_v4_rollup_backfill` and
    /// later steps). This is a full, deterministic rebuild — not an
    /// incremental patch — so it produces bit-identical rows to what
    /// per-session incremental upserts would have produced, regardless of
    /// how many [`Self::observe_bulk`] calls deferred rollup maintenance
    /// since the last rebuild. Clears the `rollups_stale` marker in the same
    /// transaction as the rebuild, so a crash between the two can never leave
    /// the marker cleared while rollups are still wrong.
    pub fn rebuild_rollups(&self) -> Result<()> {
        self.rebuild_rollups_scoped(RollupScope::EntireLedger)
    }

    fn rebuild_rollups_scoped(&self, scope: RollupScope) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        rebuild_rollups_in_transaction(&transaction, scope)?;
        clear_rollups_stale(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    /// Runs [`Self::rebuild_rollups`] only if the `rollups_stale` marker is
    /// set, returning whether it did. The only callers are the bulk-scan
    /// completion path (`store::AppState::finish_history_scan`, whether or
    /// not the scan reported parse failures) and [`Self::open_with_progress`]'s
    /// crash-safety check; both treat "nothing was ever deferred" as a cheap
    /// no-op rather than an unconditional full-table rebuild every time.
    pub fn rebuild_rollups_if_stale(&self) -> Result<bool> {
        self.rebuild_rollups_if_stale_reporting_scope()
            .map(|outcome| !matches!(outcome, RollupRebuildOutcome::NothingDeferred))
    }

    /// [`Self::rebuild_rollups_if_stale`], additionally reporting how much
    /// was rebuilt: `None` when nothing was deferred, otherwise the number of
    /// sessions covered (`None` inside, for the whole ledger).
    ///
    /// The scan-completion path rebuilds only the sessions recorded as having
    /// deferred (issue #154). Before this, `observe_bulk` deferred and set a
    /// single whole-store marker, and since a bulk scan runs on every
    /// startup, the marker was always set — so ~100 changed files out of
    /// ~4,500 triggered a full O(entire ledger) recompute, 22.5 s in the
    /// worst recorded field run.
    ///
    /// Falls back to the whole ledger when the marker is set but no
    /// per-session rows are recorded. That is exactly a database left by an
    /// older build, which recorded only the boolean — rebuilding nothing for
    /// it would silently leave stale rollups serving queries.
    ///
    /// The crash-safety invariant is unchanged: the marker is cleared in the
    /// same transaction as the rebuild, and the per-session rows are deleted
    /// there too, so a crash between them cannot leave the marker cleared
    /// with rollups still stale.
    pub fn rebuild_rollups_if_stale_reporting_scope(&self) -> Result<RollupRebuildOutcome> {
        let mut connection = self.connection()?;
        if !rollups_are_stale(&connection)? {
            return Ok(RollupRebuildOutcome::NothingDeferred);
        }
        let pending = pending_rollup_session_count(&connection)?;
        let (scope, outcome) = if pending == 0 {
            (
                RollupScope::EntireLedger,
                RollupRebuildOutcome::EntireLedger,
            )
        } else {
            (
                RollupScope::DeferredSessions,
                RollupRebuildOutcome::Scoped { sessions: pending },
            )
        };
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        rebuild_rollups_in_transaction(&transaction, scope)?;
        clear_rollups_stale(&transaction)?;
        transaction.commit()?;
        Ok(outcome)
    }

    /// Total `session_json` bytes currently stored, across every session's
    /// *current* snapshot version only (superseded versions are deleted by
    /// [`store_snapshot`] the moment a new one is written, so this is never
    /// inflated by history). A pure SQL aggregate over the stored blob
    /// column — the content is measured, never deserialized, to compute it.
    fn session_json_bytes(&self) -> Result<u64> {
        let connection = self.connection()?;
        let bytes: i64 = connection.query_row(
            "SELECT COALESCE(SUM(LENGTH(s.session_json)), 0)
             FROM durable_sessions d
             JOIN session_snapshots s
               ON s.session_key = d.session_key AND s.version = d.current_snapshot_version",
            [],
            |row| row.get(0),
        )?;
        Ok(bytes.max(0) as u64)
    }

    /// Snapshot of [`RebuildEvidence`] for the corpus right now. Exposed on
    /// its own (not only folded into [`Self::rebuild_from_transcripts`]) so
    /// a caller can report "before" evidence even when it chooses not to
    /// proceed, and so a test can assert on it independently.
    pub fn rebuild_evidence(&self) -> Result<RebuildEvidence> {
        let mut sessions = 0usize;
        let mut rate_limit_points = 0usize;
        self.stream_sessions(|stored| {
            sessions += 1;
            rate_limit_points += stored.session.rate_limits_history.len();
        })?;
        let session_json_bytes = self.session_json_bytes()?;
        Ok(RebuildEvidence {
            sessions,
            rate_limit_points,
            session_json_bytes,
        })
    }

    /// Re-parses every archived session from its source transcript and
    /// durably rewrites it, so a stored snapshot picks up whatever the
    /// current parser now does differently — issue #162's opt-in escape
    /// hatch for #153's collapsing never reaching a session that is never
    /// re-scanned once archived. The transcripts on disk stay the source of
    /// truth throughout: nothing here invents or discards content that a
    /// fresh parse of the same file would not itself produce.
    ///
    /// Three things deliberately never lose a session's existing stored
    /// snapshot: a source path that no longer exists on disk (counted in
    /// `sessions_missing_transcript` — the ledger is the only remaining
    /// record for that session, so a maintenance rebuild must not be able to
    /// erase it), a re-parse the adapter declines (`Ok(None)`), and a parse
    /// error. All three fall through to `sessions_failed`/
    /// `sessions_missing_transcript` and simply move on to the next session.
    ///
    /// Writes go through [`Self::observe_bulk_batch`]/[`Self::observe_bulk`]
    /// — the same deferred-rollup path a bulk scan uses (issue #132) — in
    /// batches of [`SCAN_WRITE_BATCH_SIZE`], for the same ~160x-vs-per-session-
    /// commit reason `observe_bulk_batch`'s own doc comment measures. That
    /// choice is also this method's crash-safety story, not just its
    /// throughput one: every batch commits as one all-or-nothing transaction
    /// that durably marks `rollups_stale` before returning, so a process
    /// killed at any point — mid-batch, between batches, or before the
    /// final [`Self::rebuild_rollups_if_stale`] call below ever runs — is
    /// exactly the interrupted-bulk-scan scenario issue #132's crash-safety
    /// net already exists for: every already-committed batch's sessions are
    /// fully, correctly written; every not-yet-processed session is
    /// untouched, still holding its previous (valid, complete) snapshot; and
    /// the next [`Self::open`]/[`Self::open_with_progress`] rebuilds rollups
    /// from scratch before this store is ever handed to a caller again. A
    /// half-rebuilt ledger is never a half-*written* one.
    ///
    /// `should_cancel` is polled once per session; a `true` stops before
    /// that session is parsed (nothing already committed is undone) and
    /// `RebuildOutcome::cancelled` is set. `on_progress(done, total)` is
    /// called once before the first session and once after every session
    /// (`done` counting every outcome — reparsed, missing, or failed —
    /// alike). `on_session_rewritten` fires once per durably-written
    /// session, so a caller can publish the update to any in-memory
    /// projection the way it already does for a normal scan's writes.
    ///
    /// `scan_cache`, when given, closes the gap issue #174 reports: this
    /// method rewrites the history store, but a populated scan cache still
    /// holds whatever it cached before the rebuild ran, and the very next
    /// scan trusts any row whose `(size, mtime_ms)` still matches the file
    /// on disk without re-parsing it — replaying that stale content straight
    /// back into the ledger and undoing the rebuild's entire benefit within
    /// one scan. Every session already gets re-parsed here for the history
    /// store's own sake, so folding the same freshly-collapsed `Session`
    /// into the scan cache costs no extra parse, just one more keyed write
    /// per session ([`record_scan_cache_refresh`]). A declined/failed
    /// re-parse leaves nothing valid to write ([`record_scan_cache_invalidation`]).
    /// Either way, nothing is deleted per session directly: a single
    /// [`sweep_normalized_scan_cache_duplicates`] pass at the end reconciles
    /// the whole cache against what this rebuild touched, because the exact
    /// key [`resolve_scan_cache_key_and_stamp`] resolves (the file's
    /// on-disk casing) is not always the key a real scan actually cached
    /// the stale row under (the *configured provider root's* casing, for
    /// the root portion of the path) — see that function's own doc comment.
    /// `None` (scan cache unavailable, or the caller chooses not to touch
    /// it) skips this entirely and reproduces the pre-#174 behavior.
    pub fn rebuild_from_transcripts(
        &self,
        mut on_progress: impl FnMut(usize, usize),
        mut on_session_rewritten: impl FnMut(BulkObserveOutcome),
        should_cancel: impl Fn() -> bool,
        scan_cache: Option<&ScanCache>,
    ) -> Result<RebuildOutcome> {
        struct WorkItem {
            path: PathBuf,
            harness: crate::provider::ProviderId,
            archived: bool,
        }

        // One streaming pass builds the worklist and measures "before" at
        // once, rather than a separate full-corpus pass for each — the same
        // O(one-session)-resident discipline `stream_sessions` documents on
        // itself. `items` itself only holds a path/provider/bool triple per
        // session (kilobytes for a real corpus), never session content.
        let mut items: Vec<WorkItem> = Vec::new();
        let mut before = RebuildEvidence::default();
        self.stream_sessions(|stored| {
            before.sessions += 1;
            before.rate_limit_points += stored.session.rate_limits_history.len();
            items.push(WorkItem {
                path: PathBuf::from(&stored.session.file_path),
                harness: stored.session.harness.clone(),
                archived: stored.session.archived,
            });
        })?;
        before.session_json_bytes = self.session_json_bytes()?;

        let total = items.len();
        let registry = ProviderRegistry::builtin();
        // A fresh generation for this pass's `source_locations.seen_generation`
        // bookkeeping only (see `observe_one_in_transaction`) — this never
        // calls `finish_scan`, so nothing about source availability is ever
        // touched or marked missing by a rebuild; only durable content is.
        let generation = self.begin_scan()?;

        let mut reparsed = 0usize;
        let mut missing = 0usize;
        let mut failed = 0usize;
        let mut cancelled = false;
        let mut batch: Vec<(PathBuf, Session)> = Vec::with_capacity(SCAN_WRITE_BATCH_SIZE);
        // Issue #174: which normalized paths this pass touched in the scan
        // cache, and the one key that now correctly represents each —
        // `sweep_normalized_scan_cache_duplicates` reconciles the whole
        // cache against this once, after the loop, rather than per session.
        let mut scan_cache_touched: HashMap<String, Option<String>> = HashMap::new();

        on_progress(0, total);
        for (index, item) in items.iter().enumerate() {
            if should_cancel() {
                cancelled = true;
                break;
            }

            if !item.path.exists() {
                missing += 1;
            } else if let Some(adapter) = registry.adapter(&item.harness) {
                let kind = if item.archived {
                    ProviderSourceKind::Archived
                } else {
                    ProviderSourceKind::Live
                };
                let observed_before = crate::transcript::source_generation(&item.path);
                match adapter.parse_file(&item.path, kind) {
                    Ok(Some(session)) => {
                        // Issue #174: fold this pass's own re-parse straight
                        // into the scan cache so the very next scan hits the
                        // freshly-collapsed session instead of whatever was
                        // cached before the rebuild ran. Must happen before
                        // `session` moves into `batch` below.
                        if let Some(cache) = scan_cache.filter(|_| adapter.uses_scan_cache()) {
                            record_scan_cache_refresh(
                                cache,
                                &item.path,
                                &session,
                                observed_before.as_deref(),
                                &mut scan_cache_touched,
                            );
                        }
                        batch.push((item.path.clone(), session));
                        if batch.len() >= SCAN_WRITE_BATCH_SIZE {
                            flush_rebuild_batch(
                                self,
                                &mut batch,
                                generation,
                                &mut reparsed,
                                &mut failed,
                                &mut on_session_rewritten,
                            )?;
                        }
                    }
                    // The adapter no longer recognizes this file as a
                    // session on re-parse, or parsing it failed outright.
                    // Either way the transcript exists but this pass cannot
                    // trust a replacement from it, so the existing stored
                    // snapshot is left exactly as it was. Any scan-cache row
                    // for it is a different story: it may still hold
                    // pre-rebuild content a later scan would happily replay
                    // (issue #174), so it is marked for removal by the
                    // sweep below rather than left stale even though the
                    // history store keeps its own snapshot untouched.
                    Ok(None) => {
                        if scan_cache.is_some() {
                            record_scan_cache_invalidation(&item.path, &mut scan_cache_touched);
                        }
                        failed += 1;
                    }
                    Err(error) => {
                        tracing::warn!(
                            "rebuild: could not parse {}: {}",
                            item.path.display(),
                            error
                        );
                        if scan_cache.is_some() {
                            record_scan_cache_invalidation(&item.path, &mut scan_cache_touched);
                        }
                        failed += 1;
                    }
                }
            } else {
                tracing::warn!(
                    "rebuild: no registered provider for {} ({})",
                    item.harness,
                    item.path.display()
                );
                failed += 1;
            }
            on_progress(index + 1, total);
        }
        flush_rebuild_batch(
            self,
            &mut batch,
            generation,
            &mut reparsed,
            &mut failed,
            &mut on_session_rewritten,
        )?;

        // Runs regardless of `cancelled`, for the same reason as the rollup
        // rebuild below: `scan_cache_touched` only reflects sessions this
        // pass actually reached, so reconciling it now is safe and leaves
        // nothing for an interrupted run to half-finish later.
        if let Some(cache) = scan_cache {
            sweep_normalized_scan_cache_duplicates(cache, &scan_cache_touched);
        }

        // Runs regardless of `cancelled`: every batch already committed its
        // facts and durably marked `rollups_stale` (deferred rollups, same
        // as a bulk scan), so resolving it now — rather than leaving it for
        // the next app restart's crash-safety check — makes this process's
        // own ledger reads consistent immediately.
        self.rebuild_rollups_if_stale()?;
        let after = self.rebuild_evidence()?;

        Ok(RebuildOutcome {
            sessions_considered: total,
            sessions_reparsed: reparsed,
            sessions_missing_transcript: missing,
            sessions_failed: failed,
            cancelled,
            before,
            after,
        })
    }

    /// Reclaims freed pages after a rebuild (issue #162). Every write path
    /// in this module already replaces rather than accumulates content —
    /// [`store_snapshot`] deletes a session's superseded snapshot version in
    /// the same transaction that writes its new one — so re-parsing a
    /// duplicate-heavy corpus does shrink what is logically stored. SQLite
    /// itself does not shrink the file for that alone: freed pages go on an
    /// internal free list for reuse by future writes, not back to the
    /// filesystem, so the file measured by [`Self::database_footprint`]
    /// stays exactly as large until a `VACUUM` rewrites it. Must run outside
    /// any transaction; briefly holds the writer connection exclusively,
    /// like [`Self::stream_sessions`] or a bulk write.
    ///
    /// In WAL mode `VACUUM` itself writes the *entire* rebuilt database
    /// through the WAL rather than in place, so without a checkpoint
    /// afterward the WAL balloons to roughly the database's own size and
    /// nothing folds it back — issue #167 measured this turning a 3.36 GB
    /// ledger's rebuild into a net +1.4 GB on disk while the UI reported
    /// success. [`checkpoint_after_vacuum`] performs that checkpoint; see
    /// its doc comment for how a blocked checkpoint is handled.
    pub fn vacuum(&self) -> Result<()> {
        let connection = self.connection()?;
        connection.execute_batch("VACUUM;")?;
        checkpoint_after_vacuum(&connection)?;
        Ok(())
    }

    /// Marks locations not seen in this completed, newest scan as missing.
    /// No session, artifact, snapshot, or normalized event is deleted.
    /// Returns the distinct session keys any changed `source_locations` row
    /// belongs to (issue #132/#140), so a caller can refresh exactly those
    /// sessions' in-memory availability with [`Self::load_one`] instead of
    /// re-hydrating the whole corpus. A session can own more than one
    /// `source_locations` row (duplicate provider IDs under multiple roots),
    /// so the returned keys are deduplicated.
    pub fn finish_scan(&self, generation: i64) -> Result<Vec<String>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut keys: Vec<String> = {
            let mut statement = transaction.prepare(
                "UPDATE source_locations SET present = 0
                 WHERE present = 1 AND seen_generation < ?1
                   AND ?1 = (SELECT CAST(value AS INTEGER) FROM history_meta WHERE key = 'scan_generation')
                 RETURNING session_key",
            )?;
            let rows = statement
                .query_map([generation], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        keys.sort_unstable();
        keys.dedup();
        lifecycle::refresh_missing(&transaction)?;
        transaction.commit()?;
        Ok(keys)
    }

    /// Marks a single source observation missing without touching its archive.
    pub fn mark_path_missing(&self, path: &Path) -> Result<Option<StoredSession>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let path = source_path_key(path);
        let session_key: Option<String> = transaction
            .query_row(
                "SELECT session_key FROM source_locations WHERE path = ?1",
                [path.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(session_key) = session_key else {
            return Ok(None);
        };
        transaction.execute(
            "UPDATE source_locations SET present = 0 WHERE path = ?1",
            [path.as_str()],
        )?;
        lifecycle::refresh_missing(&transaction)?;
        let stored = load_one(&transaction, &session_key)?;
        transaction.commit()?;
        Ok(Some(stored))
    }

    /// Stores a revision of a materialized session driven by a
    /// metadata-level change — a local overlay such as a `session_index`
    /// thread name, applied after the transcript has already been observed.
    /// It deliberately does not create or alter source locations.
    ///
    /// **What is written is the whole `Session`, not only metadata.** The
    /// snapshot is `serde_json`-serialized in full into `session_snapshots`,
    /// which includes `first_user_message` and every turn's `user_message`
    /// and `last_agent_message`. That is deliberate — the text backs
    /// session-name fallback and search — but the older "metadata-only
    /// snapshot" wording described the *trigger* and read as a claim about
    /// the *contents* (issue #38, where the maintainer amended the storage
    /// criterion rather than the behaviour, and flagged this comment as
    /// inaccurate).
    ///
    /// The distinction is load-bearing, not pedantic. Local snapshots may
    /// retain message text and inherit the same no-upload handling as the
    /// transcripts they were parsed from. Derived aggregates, exports,
    /// diagnostics, and anything leaving the device still exclude it. Any
    /// future sync must project a filtered view rather than read these
    /// snapshots directly — see `docs/adr/0003` and #49.
    pub fn update_snapshot(&self, session: &Session) -> Result<StoredSession> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = update_snapshot_in_transaction(&transaction, session)?;
        transaction.commit()?;
        drop(connection);
        self.load_one(&key)
    }

    /// Batched variant of [`Self::update_snapshot`] (issue #141): every
    /// session in `sessions` is written inside **one** shared transaction
    /// instead of one transaction per session — the same batching direction
    /// [`Self::observe_bulk_batch`] took for the scan's own write path (issue
    /// #132), applied here to the session-index overlay's metadata-only
    /// write path, which #132 never touched.
    ///
    /// On any single item's error the whole transaction rolls back (nothing
    /// in this batch is partially persisted) and the error is returned;
    /// callers are expected to fall back to [`Self::update_snapshot`] to
    /// retry the batch one session at a time
    /// (`AppState::persist_session_metadata_batch` is the only caller and
    /// does exactly this), preserving the same per-session failure isolation
    /// the non-batched path has always had.
    pub fn update_snapshot_batch(&self, sessions: &[Session]) -> Result<Vec<StoredSession>> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut keys = Vec::with_capacity(sessions.len());
        for session in sessions {
            keys.push(update_snapshot_in_transaction(&transaction, session)?);
        }
        transaction.commit()?;
        let mut out = Vec::with_capacity(keys.len());
        for key in &keys {
            out.push(load_one(&connection, key)?);
        }
        Ok(out)
    }

    /// Targeted write for the session-index overlay — genuinely metadata
    /// only, unlike [`Self::update_snapshot`], since it touches two columns
    /// and never serializes session content at all (issue
    /// #141 field regression): `updates` is `(durable key, new thread_name)`
    /// pairs, sourced directly from the just-patched `ResidentSession`
    /// summaries.
    ///
    /// Investigation: [`Self::update_snapshot`]/[`Self::update_snapshot_batch`]
    /// are the general-purpose metadata-overlay write — they accept a full
    /// caller-supplied `Session` because a caller's in-memory copy can
    /// legitimately diverge from the ledger's own facts (a failed observe
    /// leaves the caller ahead or behind), so `update_snapshot_in_transaction`
    /// must reload the current durable snapshot a *second* time to detect
    /// that divergence and mark `ledger_dirty` accordingly. The session-index
    /// overlay never has that problem — it only ever changes `thread_name`
    /// — but the old call site (`commands::spawn_scan`) still had to go
    /// through `AppState::full_sessions` first (a ledger read of the full
    /// content, ~367 sessions × ~1 MB in the field recording that flagged
    /// this) purely to hand a complete `Session` back to the generic write
    /// path, which then read the same content again internally for the
    /// divergence check it does not need here.
    ///
    /// This function reads the current durable snapshot exactly once (there
    /// is no way to avoid that read at all: `session_json` is the *only*
    /// place `thread_name` is durably stored — there is no separate metadata
    /// column, so any write, however small the change, must read-and-rewrite
    /// the full blob; that part is schema-inherent, not something this
    /// change can eliminate), patches `thread_name` on that copy, and writes
    /// it straight back. Because the content this writes back is exactly
    /// what the ledger already had except for the one field, it cannot
    /// diverge from the ledger's own fact tables the way a caller-supplied
    /// `Session` could — so the divergence check and its `ledger_dirty`
    /// marking do not apply and are skipped entirely. Net effect versus the
    /// old path: one read and one write per changed session, not three reads
    /// and one write, and zero full session content ever crosses into
    /// `AppState`.
    ///
    /// Same batching/failure shape as [`Self::update_snapshot_batch`]: one
    /// shared transaction, whole-batch rollback on any single item's error,
    /// and the caller (`AppState::persist_thread_name_overlay_batch`) falls
    /// back to one-at-a-time retries on a batch failure.
    pub fn overlay_thread_names(&self, updates: &[(String, Option<String>)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (key, thread_name) in updates {
            overlay_thread_name_in_transaction(&transaction, key, thread_name.as_deref())?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Every project-identity override row (local aliases and/or merges,
    /// #41). Both are reversible: deleting or clearing a row never touches
    /// the auto-computed `durable_sessions.project_*` columns or a source
    /// transcript.
    pub fn list_project_overrides(&self) -> Result<Vec<ProjectOverrideRow>> {
        // Dedicated read connection (issue #132), not `self.connection()`:
        // this is on `ipc.resolve_projects`'s hot path, which must not queue
        // behind a bulk scan's writer-mutex transactions the way it did
        // before this change (WAL allows a fresh reader connection to
        // proceed concurrently with an in-progress writer transaction).
        // Mirrors `range_totals_multi`'s existing pattern.
        let connection = self.open_reader()?;
        load_project_overrides_controlled(&connection, self.query_control.as_ref())
            .map(|map| map.into_values().collect())
    }

    /// Sets (`Some`) or clears (`None`) a local display-label alias for
    /// `project_key`. Never rewrites the auto-computed `project_label`.
    pub fn set_project_alias(&self, project_key: &str, display_label: Option<&str>) -> Result<()> {
        let connection = self.connection()?;
        let now = now_ms();
        connection.execute(
            "INSERT INTO project_overrides(project_key, display_label, canonical_project_key, updated_at_ms)
             VALUES(?1, ?2, NULL, ?3)
             ON CONFLICT(project_key) DO UPDATE SET display_label = ?2, updated_at_ms = ?3",
            params![project_key, display_label, now],
        )?;
        prune_empty_project_override(&connection, project_key)?;
        Ok(())
    }

    /// Merges `source_key` to display under `canonical_key`: every session
    /// auto-computed under `source_key` reports as `canonical_key` once
    /// resolved via [`resolve_canonical_project_key`]. Rejects merging a key
    /// into itself and rejects creating a cycle.
    pub fn merge_project(&self, source_key: &str, canonical_key: &str) -> Result<()> {
        if source_key == canonical_key {
            bail!("cannot merge a project into itself");
        }
        let connection = self.connection()?;
        let overrides = load_project_overrides(&connection)?;
        // A merge of source -> canonical creates a cycle exactly when
        // canonical can already (transitively, through existing overrides)
        // reach source: the resulting chain would be
        // `source -> canonical -> ... -> source`.
        if project_key_reaches(&overrides, canonical_key, source_key) {
            bail!("merging {source_key} into {canonical_key} would create a cycle");
        }
        let now = now_ms();
        connection.execute(
            "INSERT INTO project_overrides(project_key, display_label, canonical_project_key, updated_at_ms)
             VALUES(?1, NULL, ?2, ?3)
             ON CONFLICT(project_key) DO UPDATE SET canonical_project_key = ?2, updated_at_ms = ?3",
            params![source_key, canonical_key, now],
        )?;
        Ok(())
    }

    /// Removes a merge redirect for `project_key` (an existing alias is
    /// preserved). The reversal for `merge_project`.
    pub fn unmerge_project(&self, project_key: &str) -> Result<()> {
        let connection = self.connection()?;
        let now = now_ms();
        connection.execute(
            "INSERT INTO project_overrides(project_key, display_label, canonical_project_key, updated_at_ms)
             VALUES(?1, NULL, NULL, ?2)
             ON CONFLICT(project_key) DO UPDATE SET canonical_project_key = NULL, updated_at_ms = ?2",
            params![project_key, now],
        )?;
        prune_empty_project_override(&connection, project_key)?;
        Ok(())
    }

    /// Manually reassigns one session to `project_key` (or, when `None`, to
    /// a freshly minted standalone project key), overriding whatever it
    /// would otherwise be auto-grouped or merged into. This is the "split"
    /// primitive: it pulls exactly one session out on its own. Reversible
    /// via [`Self::clear_session_project_override`]. Never rewrites the
    /// auto-computed `durable_sessions.project_*` columns or a source
    /// transcript.
    pub fn reassign_session_project(
        &self,
        session_key: &str,
        project_key: Option<&str>,
    ) -> Result<String> {
        let connection = self.connection()?;
        let exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM durable_sessions WHERE session_key = ?1",
                [session_key],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            bail!("cannot reassign unknown durable session {session_key}");
        }
        let now = now_ms();
        let effective_key = match project_key.map(str::trim).filter(|key| !key.is_empty()) {
            Some(key) => key.to_string(),
            None => format!(
                "manual:{}",
                stable_hash(&format!("{session_key}\u{1f}{now}"))
            ),
        };
        connection.execute(
            "INSERT INTO project_session_overrides(session_key, project_key, updated_at_ms)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(session_key) DO UPDATE SET project_key = excluded.project_key, updated_at_ms = excluded.updated_at_ms",
            params![session_key, effective_key, now],
        )?;
        Ok(effective_key)
    }

    /// Reverts a manual session reassignment back to auto-computed grouping.
    pub fn clear_session_project_override(&self, session_key: &str) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "DELETE FROM project_session_overrides WHERE session_key = ?1",
            [session_key],
        )?;
        Ok(())
    }

    /// Every session-level manual project reassignment (#41 "split"), keyed
    /// by durable session key.
    pub fn list_session_project_overrides(&self) -> Result<HashMap<String, String>> {
        // Dedicated read connection; see `list_project_overrides` (issue #132).
        let connection = self.open_reader()?;
        let mut statement =
            connection.prepare("SELECT session_key, project_key FROM project_session_overrides")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect_bounded(self.query_control.as_ref())?;
        Ok(rows.into_iter().collect())
    }

    /// Re-resolves project identity for every durable session from its
    /// current snapshot, clearing any stale value from before a working
    /// directory changed on disk in a way the cheap unchanged-directory skip
    /// in `apply_project_identity` could not observe (for example, a
    /// directory that became a Git repository after its sessions were first
    /// recorded). Mirrors `resolve_working_directories`' explicit
    /// `refresh()` — this app never re-probes the filesystem automatically
    /// on every observation, only on request. Returns the number of durable
    /// sessions re-resolved.
    pub fn refresh_project_identities(&self) -> Result<usize> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = count(&transaction, "SELECT COUNT(*) FROM durable_sessions")?;
        backfill_project_identities(&transaction, None)?;
        transaction.commit()?;
        Ok(count)
    }

    /// Window-scoped rollups computed from the normalized ledger (#107).
    /// Whole hour buckets are served from the `rollup_*` tables — a few rows
    /// per session, not a re-materialization of every event — and only the
    /// (at most two) sub-hour edges of each window fall back to exact event
    /// reads. The three non-additive `ToolMetrics` fields are never summed
    /// across buckets: they are always derived, via the same
    /// `telemetry::mutation_chain_fields` formula the in-memory path uses,
    /// from merged `(turn_id, target)` chain counts, so they stay exact
    /// regardless of how a window's buckets and edges are combined.
    /// Timestamps carry the ledger's millisecond storage granularity, which
    /// the oracle also compares at. Returns one map per window containing
    /// only sessions with data in that window (the `sessions_in_ranges` wire
    /// contract).
    /// Every durable session key, cheaply.
    ///
    /// Keys only, never a snapshot blob — a UI-independent caller (issue
    /// #47's CLI/statusline path) needs the key list to drive
    /// [`Self::range_totals_multi`], and materializing sessions to get it
    /// would defeat the point of reading rollups in the first place.
    pub fn session_keys(&self) -> Result<Vec<String>> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        let mut statement = connection.prepare(BACKFILL_PROJECT_IDENTITY_KEYS_SQL)?;
        let keys = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect_bounded(self.query_control.as_ref())?;
        Ok(keys)
    }

    /// Session keys last seen at or after `cutoff_ms`, newest first.
    ///
    /// Served by the `durable_sessions(last_seen_at_ms DESC, session_key)`
    /// index #168 added, so this stays cheap on a multi-GB ledger.
    ///
    /// Exists for quota (issue #43): rate-limit observations live inside
    /// `session_json`, so a quota answer needs the handful of recently-seen
    /// sessions rather than the whole corpus. Loading every session to find
    /// them would cost exactly what #141 and #168 spent this year removing.
    ///
    /// The axis is when Odometer last *observed* the session, not when the
    /// work happened — a re-observed year-old transcript has a recent
    /// `last_seen_at_ms`. That is the right axis for quota anyway: a session
    /// Odometer has not seen in a fortnight cannot hold an observation
    /// relevant to a window measured in hours or days, and the quota code
    /// filters the points themselves by age regardless.
    /// Groups of sessions that look like the same underlying run recorded by
    /// more than one tool (issue #40).
    ///
    /// Two sessions match when they share a `first_event_fingerprint` — a
    /// content hash over the start time, first turn id, and the first usage
    /// event's model and token counts — but were stored under *different*
    /// providers. Within one provider a shared fingerprint is the existing
    /// collision case, already flagged by `collision` and handled by
    /// `refresh_collision_flags`; across providers it is the mirroring case,
    /// where the same work would otherwise be counted twice.
    ///
    /// Reports only. Deciding which copy is authoritative changes totals and
    /// is a separate decision from noticing the duplication — and a wrong
    /// automatic choice silently deletes usage from the accounting, which is
    /// worse than the double count it set out to fix.
    ///
    /// Costs one indexed group-by over `durable_sessions`; no session
    /// content is read.
    pub fn mirrored_session_groups(&self) -> Result<Vec<MirroredSessionGroup>> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        let mut statement = connection.prepare(
            "SELECT first_event_fingerprint, session_key
             FROM durable_sessions
             WHERE first_event_fingerprint IN (
               SELECT first_event_fingerprint
               FROM durable_sessions
               GROUP BY first_event_fingerprint
               HAVING COUNT(DISTINCT substr(session_key, 1, instr(session_key, ':') - 1)) > 1
             )
             ORDER BY first_event_fingerprint, session_key",
        )?;
        let mut grouped: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            self.check_query()?;
            if let Some(control) = &self.query_control {
                control.consume_row()?;
            }
            let fingerprint: String = row.get(0)?;
            let key: String = row.get(1)?;
            grouped.entry(fingerprint).or_default().push(key);
        }
        Ok(grouped
            .into_iter()
            .map(|(fingerprint, session_keys)| {
                let mut providers: Vec<String> = session_keys
                    .iter()
                    .filter_map(|key| key.split_once(':').map(|(provider, _)| provider.to_owned()))
                    .collect();
                providers.sort();
                providers.dedup();
                MirroredSessionGroup {
                    fingerprint,
                    providers,
                    session_keys,
                }
            })
            .collect())
    }

    /// Token usage per hour bucket over a window (issue #48's activity
    /// heatmap).
    ///
    /// A pure SQL aggregate over `rollup_token_totals`, whose `hour_bucket`
    /// column is exactly this grouping — the rollups were already keyed by
    /// hour, so a heatmap needs no new storage and no session content. One
    /// scan of a rollup table, not of the corpus.
    ///
    /// Bounds are in hour buckets (`timestamp_ms / 3_600_000`) and are
    /// inclusive, matching how `range_totals_multi` reads the same column.
    pub fn activity_by_hour(
        &self,
        from_bucket: Option<i64>,
        to_bucket: Option<i64>,
    ) -> Result<Vec<HourlyActivity>> {
        let (connection, control) = self.accounting_reader()?;
        let keys = self.accounting_keys_on(&connection, &control)?;
        let from = from_bucket.and_then(|b| {
            chrono::Utc
                .timestamp_millis_opt(b.saturating_mul(HOUR_MS))
                .single()
        });
        let to = to_bucket.and_then(|b| {
            chrono::Utc
                .timestamp_millis_opt(
                    b.saturating_add(1)
                        .saturating_mul(HOUR_MS)
                        .saturating_sub(1),
                )
                .single()
        });
        self.prove_accounting_on(&connection, &keys, &[(from, to)], &control)?;
        let mut statement = connection.prepare(
            "SELECT hour_bucket,
                    SUM(total_tokens),
                    SUM(input_tokens),
                    SUM(output_tokens),
                    COUNT(DISTINCT session_key)
             FROM rollup_token_totals
             WHERE (?1 IS NULL OR hour_bucket >= ?1)
               AND (?2 IS NULL OR hour_bucket <= ?2)
             GROUP BY hour_bucket
             ORDER BY hour_bucket",
        )?;
        let rows = statement
            .query_map(params![from_bucket, to_bucket], |row| {
                Ok(HourlyActivity {
                    hour_bucket: row.get(0)?,
                    total_tokens: row.get::<_, i64>(1)?.max(0) as u64,
                    input_tokens: row.get::<_, i64>(2)?.max(0) as u64,
                    output_tokens: row.get::<_, i64>(3)?.max(0) as u64,
                    sessions: row.get::<_, i64>(4)?.max(0) as u64,
                })
            })?
            .collect_bounded(Some(&control))?;
        Ok(rows)
    }

    pub fn session_keys_since(&self, cutoff_ms: i64) -> Result<Vec<String>> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        let mut statement = connection.prepare(
            "SELECT session_key FROM durable_sessions
              WHERE last_seen_at_ms >= ?1
              ORDER BY last_seen_at_ms DESC, session_key",
        )?;
        let keys = statement
            .query_map([cutoff_ms], |row| row.get::<_, String>(0))?
            .collect_bounded(self.query_control.as_ref())?;
        Ok(keys)
    }

    /// Each session's auto-computed project identity, straight from
    /// `durable_sessions`.
    ///
    /// Columns only, never a snapshot blob (issue #47's `projects` report):
    /// project identity is already denormalized onto the row by
    /// `apply_project_identity`, so grouping by project needs no session
    /// content at all. `resolve_projects` on the desktop walks
    /// `SessionSummary`s because it already holds them in memory; a
    /// UI-independent caller has no such luxury and must not materialize the
    /// corpus to answer a grouping question.
    pub fn session_project_rows(&self) -> Result<Vec<SessionProjectRow>> {
        let connection = self.open_reader()?;
        self.check_session_count(&connection)?;
        let mut statement = connection.prepare(
            "SELECT session_key, project_key, project_label, project_provenance
             FROM durable_sessions",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(SessionProjectRow {
                    session_key: row.get(0)?,
                    project_key: row.get(1)?,
                    label: row.get(2)?,
                    provenance: row.get(3)?,
                })
            })?
            .collect_bounded(self.query_control.as_ref())?;
        Ok(rows)
    }

    /// Detect older ambiguous identity records before claiming a scoped
    /// accounting total. This only reads indexed metadata/events; it never
    /// guesses which retained session to delete or drops historical usage.
    /// A short SQLite deadline and row caps make an unproved answer an error.
    pub fn has_ambiguous_accounting_identity(
        &self,
        selected_keys: &[String],
        from_ms: i64,
        to_ms: i64,
        control: &QueryControl,
    ) -> Result<bool> {
        let connection = self.open_reader()?;
        connection.busy_timeout(control.remaining().min(Duration::from_millis(50)))?;
        let progress = control.clone();
        connection.progress_handler(1000, Some(move || progress.check().is_err()))?;
        self.has_ambiguous_accounting_identity_on(
            &connection,
            selected_keys,
            from_ms,
            to_ms,
            control,
        )
    }

    fn has_ambiguous_accounting_identity_on(
        &self,
        connection: &Connection,
        selected_keys: &[String],
        from_ms: i64,
        to_ms: i64,
        control: &QueryControl,
    ) -> Result<bool> {
        control.check()?;
        if from_ms > to_ms {
            bail!("identity window end precedes start");
        }
        if selected_keys.is_empty() {
            return Ok(false);
        }
        if selected_keys.len() > control.max_sessions {
            bail!("identity session proof limit exceeded");
        }
        let selected_json = serde_json::to_string(selected_keys)?;
        if selected_json.len() > 8 * 1024 * 1024 {
            bail!("identity key proof size exceeded");
        }
        // The affected old ledgers can have a present source location routed
        // through an artifact still owned by the superseded session.
        let mut mismatches = connection.prepare(
            "SELECT l.session_key FROM json_each(?1) selected
             JOIN source_locations l ON l.session_key = selected.value
             LEFT JOIN source_artifacts a ON a.artifact_key = l.artifact_key
             WHERE a.session_key IS NULL OR a.session_key <> l.session_key
             LIMIT 1",
        )?;
        if mismatches
            .query_row([selected_json.as_str()], |_| Ok(()))
            .optional()?
            .is_some()
        {
            return Ok(true);
        }
        drop(mismatches);

        // A superseded sibling can retain the very same token event as its
        // replacement, even after all source locations have disappeared.
        // Genuine present/present collisions remain separately measurable.
        let mut pairs = connection.prepare(
            "SELECT a.session_key, b.session_key FROM durable_sessions a
             JOIN durable_sessions b
               ON b.identity_key = a.identity_key AND b.session_key > a.session_key
             WHERE a.session_key IN (SELECT value FROM json_each(?1))
               AND b.session_key IN (SELECT value FROM json_each(?1))
               AND a.collision = 1 AND b.collision = 1
               AND (a.lifecycle = 'superseded' OR b.lifecycle = 'superseded')
             LIMIT 1025",
        )?;
        let mut pair_rows = pairs.query([selected_json.as_str()])?;
        let mut examined_pairs = 0;
        let mut selected_pairs = Vec::new();
        while let Some(row) = pair_rows.next()? {
            control.consume_row()?;
            examined_pairs += 1;
            if examined_pairs > 1024 {
                bail!("identity pair proof limit exceeded");
            }
            let left: String = row.get(0)?;
            let right: String = row.get(1)?;
            selected_pairs.push((left, right));
        }
        drop(pair_rows);
        drop(pairs);

        let mut events = connection.prepare(
            "SELECT event_key, timestamp_ms FROM durable_token_events
             WHERE session_key = ?1 AND timestamp_ms >= ?2 AND timestamp_ms <= ?3
             LIMIT 4097",
        )?;
        let mut matching = connection.prepare(
            "SELECT 1 FROM durable_token_events
             WHERE session_key = ?1 AND event_key = ?2 AND timestamp_ms = ?3 LIMIT 1",
        )?;
        for (left, right) in selected_pairs {
            let mut rows = events.query(params![left, from_ms, to_ms])?;
            let mut examined_events = 0;
            while let Some(row) = rows.next()? {
                control.consume_row()?;
                examined_events += 1;
                if examined_events > 4096 {
                    bail!("identity event proof limit exceeded");
                }
                let event_key: String = row.get(0)?;
                let timestamp_ms: i64 = row.get(1)?;
                if matching
                    .query_row(params![right, event_key, timestamp_ms], |_| Ok(()))
                    .optional()?
                    .is_some()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn range_totals_multi(
        &self,
        session_keys: &[String],
        windows: &[RangeWindow],
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        self.range_totals_multi_for_scope(session_keys, session_keys, windows)
    }

    /// A delta may fetch fewer rows, but its proof covers every cached contributor.
    pub(crate) fn range_totals_multi_for_scope(
        &self,
        session_keys: &[String],
        aggregate_keys: &[String],
        windows: &[RangeWindow],
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        self.range_totals_multi_for_scope_impl(session_keys, aggregate_keys, windows, None, || {
            Ok(())
        })
    }

    pub(crate) fn range_totals_with_recorded_model_calls(
        &self,
        session_keys: &[String],
        aggregate_keys: &[String],
        windows: &[RangeWindow],
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        self.range_totals_multi_with_options(
            session_keys,
            aggregate_keys,
            windows,
            None,
            true,
            || Ok(()),
        )
    }

    pub(crate) fn range_totals_multi_with_control(
        &self,
        keys: &[String],
        windows: &[RangeWindow],
        control: &QueryControl,
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        self.range_totals_multi_for_scope_impl(keys, keys, windows, Some(control), || Ok(()))
    }

    fn range_totals_multi_for_scope_impl(
        &self,
        session_keys: &[String],
        aggregate_keys: &[String],
        windows: &[RangeWindow],
        provided: Option<&QueryControl>,
        after_proof: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        self.range_totals_multi_with_options(
            session_keys,
            aggregate_keys,
            windows,
            provided,
            false,
            after_proof,
        )
    }

    fn range_totals_multi_with_options(
        &self,
        session_keys: &[String],
        aggregate_keys: &[String],
        windows: &[RangeWindow],
        provided: Option<&QueryControl>,
        include_recorded_model_calls: bool,
        after_proof: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        let (connection, control) = self.accounting_reader_with_control(provided)?;
        self.prove_accounting_on(&connection, aggregate_keys, windows, &control)?;
        after_proof()?;
        let scope: std::collections::HashSet<_> = aggregate_keys.iter().collect();
        let fetched: std::collections::HashSet<_> = session_keys.iter().collect();
        if fetched.len() != session_keys.len()
            || session_keys.iter().any(|key| !scope.contains(key))
        {
            return Err(AccountingIntegrityError::Unverified.into());
        }
        let mut totals = self
            .range_totals_multi_on(&connection, &control, session_keys, windows)
            .map_err(AccountingIntegrityError::from_query)?;
        if include_recorded_model_calls {
            Self::attach_recorded_model_calls(&connection, &control, windows, &mut totals)
                .map_err(AccountingIntegrityError::from_query)?;
        }
        Ok(totals)
    }

    /// Claude and Gemini write at most one positive-usage event per unique
    /// assistant message ID. Codex token_count events include cumulative
    /// snapshots and carry-over, so they cannot establish a call denominator.
    fn attach_recorded_model_calls(
        connection: &Connection,
        control: &QueryControl,
        windows: &[RangeWindow],
        totals: &mut [HashMap<String, RangeTotals>],
    ) -> Result<()> {
        // Cap the extra raw-event work across both periods. The priced rollups
        // stay usable when a comparison exceeds the evidence budget.
        let mut remaining = 200_000i64;
        let mut counts = Vec::new();
        let mut statement = connection.prepare(
            "SELECT count(*), count(request_input_tokens)
             FROM (
               SELECT request_input_tokens
               FROM durable_token_events INDEXED BY durable_token_events_session_timestamp_idx
               WHERE session_key = ?1 AND timestamp_ms BETWEEN ?2 AND ?3
                 AND (input_tokens > 0 OR output_tokens > 0 OR total_tokens > 0)
               LIMIT ?4
             )",
        )?;
        for (index, ((from, to), window)) in windows.iter().zip(totals.iter()).enumerate() {
            let (Some(from), Some(to)) = (from, to) else {
                continue;
            };
            for key in window.keys() {
                if !matches!(key.split_once(':'), Some(("claude_code" | "gemini_cli", _))) {
                    continue;
                }
                control.check()?;
                let (usage_events, calls): (i64, i64) = statement.query_row(
                    params![
                        key,
                        from.timestamp_millis(),
                        to.timestamp_millis(),
                        remaining + 1
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if usage_events > remaining {
                    // Drop all call counts so the optional evidence remains
                    // independent of the order of the session hash maps.
                    return Ok(());
                }
                remaining -= usage_events;
                if calls == usage_events {
                    counts.push((index, key.clone(), u64::try_from(calls)?));
                }
            }
        }
        for (index, key, count) in counts {
            if let Some(range) = totals[index].get_mut(&key) {
                range.recorded_model_calls = Some(count);
            }
        }
        Ok(())
    }

    fn range_totals_multi_on(
        &self,
        connection: &Connection,
        control: &QueryControl,
        session_keys: &[String],
        windows: &[RangeWindow],
    ) -> Result<Vec<HashMap<String, RangeTotals>>> {
        control.check()?;
        {
            if session_keys.len() > control.max_sessions {
                bail!("query session limit exceeded ({})", control.max_sessions);
            }
            if windows.len() > control.max_windows {
                bail!("query window limit exceeded ({})", control.max_windows);
            }
            if session_keys
                .len()
                .checked_mul(windows.len())
                .is_none_or(|cells| cells > control.max_rows)
            {
                bail!("query result cardinality limit exceeded");
            }
            for (from, to) in windows {
                if matches!((from, to), (Some(from), Some(to)) if from > to) {
                    bail!("query end precedes start");
                }
            }
        }
        let mut out: Vec<HashMap<String, RangeTotals>> = vec![HashMap::new(); windows.len()];

        let window_ms: Vec<(Option<i64>, Option<i64>)> = windows
            .iter()
            .map(|(from, to)| {
                (
                    from.map(|value| value.timestamp_millis()),
                    to.map(|value| value.timestamp_millis()),
                )
            })
            .collect();
        let plans: Vec<WindowPlan> = window_ms
            .iter()
            .map(|(from_ms, to_ms)| plan_window(*from_ms, *to_ms))
            .collect();
        // The union of every window's sub-hour edges, deduplicated, so each
        // session issues at most one edge query per fact table regardless of
        // how many windows were requested.
        let mut edge_ranges: Vec<(i64, i64)> = Vec::new();
        for plan in &plans {
            for edge in &plan.edges {
                if !edge_ranges.contains(edge) {
                    edge_ranges.push(*edge);
                }
            }
        }
        let full_bucket_ranges: Vec<_> =
            plans.iter().filter_map(|plan| plan.full_buckets).collect();
        let finding_ranges: Vec<_> = window_ms
            .iter()
            .map(|(from, to)| (from.unwrap_or(i64::MIN), to.unwrap_or(i64::MAX)))
            .collect();
        const KEY_CHUNK: usize = 200;
        for chunk in session_keys.chunks(KEY_CHUNK) {
            control.check()?;
            let in_clause = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let range_start = chunk.len() + 1;
            let bucket_predicate =
                interval_predicate_sql_from("hour_bucket", &full_bucket_ranges, range_start);
            let mut finding_predicate =
                interval_predicate_sql_from("timestamp_ms", &finding_ranges, range_start);
            if window_ms.contains(&(None, None)) {
                finding_predicate.push_str(" OR timestamp_ms IS NULL");
            }
            let edge_predicate =
                interval_predicate_sql_from("timestamp_ms", &edge_ranges, range_start);

            let bucket_params = chunk_interval_params(chunk, &full_bucket_ranges);
            let bucket_refs: Vec<&dyn rusqlite::ToSql> =
                bucket_params.iter().map(|v| v.as_ref()).collect();
            let finding_params = chunk_interval_params(chunk, &finding_ranges);
            let finding_refs: Vec<&dyn rusqlite::ToSql> =
                finding_params.iter().map(|v| v.as_ref()).collect();
            let edge_params = chunk_interval_params(chunk, &edge_ranges);
            let edge_refs: Vec<&dyn rusqlite::ToSql> =
                edge_params.iter().map(|v| v.as_ref()).collect();

            let mut token_by_key: HashMap<String, Vec<(i64, String, String, TokenTotals)>> =
                HashMap::new();
            let mut tool_by_key: HashMap<String, Vec<(i64, String, ToolMetrics)>> = HashMap::new();
            type ChainEntry = (i64, String, String, String, u64);
            let mut chain_by_key: HashMap<String, Vec<ChainEntry>> = HashMap::new();
            let mut dim_by_key: HashMap<String, Vec<(i64, String, String, ToolDimensionMetrics)>> =
                HashMap::new();
            let mut finding_by_key: HashMap<String, Vec<OptimizationFinding>> = HashMap::new();
            let mut edge_tokens_by_key: HashMap<String, Vec<TokenHistoryPoint>> = HashMap::new();
            let mut edge_tools_by_key: HashMap<String, Vec<ToolObservation>> = HashMap::new();
            let mut edge_dims_by_key: HashMap<String, Vec<DimensionEdgeEvent>> = HashMap::new();

            if !full_bucket_ranges.is_empty() {
                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, hour_bucket, model, service_tier, input_tokens, cached_input_tokens,
                            output_tokens, reasoning_output_tokens, total_tokens, cache_creation_input_tokens,
                            cache_creation_5m_input_tokens, cache_creation_1h_input_tokens
                     FROM rollup_token_totals WHERE session_key IN ({in_clause}) AND ({bucket_predicate})"
                ))?;
                for row in stmt
                    .query_map(bucket_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            (
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                TokenTotals {
                                    input_tokens: row.get::<_, i64>(4)? as u64,
                                    cached_input_tokens: row.get::<_, i64>(5)? as u64,
                                    output_tokens: row.get::<_, i64>(6)? as u64,
                                    reasoning_output_tokens: row.get::<_, i64>(7)? as u64,
                                    total_tokens: row.get::<_, i64>(8)? as u64,
                                    cache_creation_input_tokens: row.get::<_, i64>(9)? as u64,
                                    cache_creation_5m_input_tokens: row.get::<_, i64>(10)? as u64,
                                    cache_creation_1h_input_tokens: row.get::<_, i64>(11)? as u64,
                                },
                            ),
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    token_by_key.entry(row.0).or_default().push(row.1);
                }

                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, hour_bucket, model, calls, reads, searches, mutations, commands, other,
                            successes, failures, unknown, duration_ms, output_bytes,
                            core_origin_calls, mcp_origin_calls, provider_origin_calls, unknown_origin_calls
                     FROM rollup_tool_metrics WHERE session_key IN ({in_clause}) AND ({bucket_predicate})"
                ))?;
                for row in stmt
                    .query_map(bucket_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            (
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                ToolMetrics {
                                    calls: row.get::<_, i64>(3)? as u64,
                                    reads: row.get::<_, i64>(4)? as u64,
                                    searches: row.get::<_, i64>(5)? as u64,
                                    mutations: row.get::<_, i64>(6)? as u64,
                                    commands: row.get::<_, i64>(7)? as u64,
                                    other: row.get::<_, i64>(8)? as u64,
                                    successes: row.get::<_, i64>(9)? as u64,
                                    failures: row.get::<_, i64>(10)? as u64,
                                    unknown: row.get::<_, i64>(11)? as u64,
                                    duration_ms: row.get::<_, i64>(12)? as u64,
                                    output_bytes: row.get::<_, i64>(13)? as u64,
                                    core_origin_calls: row.get::<_, i64>(14)? as u64,
                                    mcp_origin_calls: row.get::<_, i64>(15)? as u64,
                                    provider_origin_calls: row.get::<_, i64>(16)? as u64,
                                    unknown_origin_calls: row.get::<_, i64>(17)? as u64,
                                    ..Default::default()
                                },
                            ),
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    tool_by_key.entry(row.0).or_default().push(row.1);
                }

                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, hour_bucket, model, turn_id, target, mutation_count
                     FROM rollup_mutation_chains WHERE session_key IN ({in_clause}) AND ({bucket_predicate})"
                ))?;
                for row in stmt
                    .query_map(bucket_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            (
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, i64>(5)? as u64,
                            ),
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    chain_by_key.entry(row.0).or_default().push(row.1);
                }

                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, hour_bucket, dimension_kind, dimension_value, calls, failures, output_bytes, duration_ms
                     FROM rollup_tool_dimensions WHERE session_key IN ({in_clause}) AND ({bucket_predicate})"
                ))?;
                for row in stmt
                    .query_map(bucket_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            (
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                ToolDimensionMetrics {
                                    calls: row.get::<_, i64>(4)? as u64,
                                    failures: row.get::<_, i64>(5)? as u64,
                                    output_bytes: row.get::<_, i64>(6)? as u64,
                                    duration_ms: row.get::<_, i64>(7)? as u64,
                                    tokens: 0,
                                },
                            ),
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    dim_by_key.entry(row.0).or_default().push(row.1);
                }
            }

            {
                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, timestamp_ms, rule_id, severity, avoidable_calls
                     FROM durable_finding_events WHERE session_key IN ({in_clause}) AND ({finding_predicate})"
                ))?;
                for row in stmt
                    .query_map(finding_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            OptimizationFinding {
                                timestamp: row
                                    .get::<_, Option<i64>>(1)?
                                    .and_then(|ms| chrono::Utc.timestamp_millis_opt(ms).single()),
                                rule_id: row.get(2)?,
                                severity: row.get(3)?,
                                avoidable_calls: row.get::<_, i64>(4)? as u64,
                                ..OptimizationFinding::default()
                            },
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    finding_by_key.entry(row.0).or_default().push(row.1);
                }
            }

            if !edge_ranges.is_empty() {
                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, timestamp_ms, model, service_tier, request_input_tokens,
                            cumulative_total_tokens, input_tokens, cached_input_tokens,
                            output_tokens, reasoning_output_tokens, total_tokens,
                            cache_creation_input_tokens, cache_creation_5m_input_tokens, cache_creation_1h_input_tokens
                     FROM durable_token_events WHERE session_key IN ({in_clause}) AND ({edge_predicate})
                     ORDER BY timestamp_ms, event_index"
                ))?;
                for row in stmt
                    .query_map(edge_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            TokenHistoryPoint {
                                timestamp: chrono::Utc
                                    .timestamp_millis_opt(row.get::<_, i64>(1)?)
                                    .single()
                                    .unwrap_or_default(),
                                model: row.get(2)?,
                                service_tier: row.get(3)?,
                                request_input_tokens: row
                                    .get::<_, Option<i64>>(4)?
                                    .map(|value| value as u64),
                                total_tokens: row.get::<_, i64>(5)? as u64,
                                delta: TokenTotals {
                                    input_tokens: row.get::<_, i64>(6)? as u64,
                                    cached_input_tokens: row.get::<_, i64>(7)? as u64,
                                    output_tokens: row.get::<_, i64>(8)? as u64,
                                    reasoning_output_tokens: row.get::<_, i64>(9)? as u64,
                                    total_tokens: row.get::<_, i64>(10)? as u64,
                                    cache_creation_input_tokens: row.get::<_, i64>(11)? as u64,
                                    cache_creation_5m_input_tokens: row.get::<_, i64>(12)? as u64,
                                    cache_creation_1h_input_tokens: row.get::<_, i64>(13)? as u64,
                                },
                            },
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    edge_tokens_by_key.entry(row.0).or_default().push(row.1);
                }

                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, timestamp_ms, model, kind, outcome, turn_id, target, duration_ms, output_bytes, origin
                     FROM durable_tool_events WHERE session_key IN ({in_clause}) AND ({edge_predicate})
                     ORDER BY timestamp_ms"
                ))?;
                for row in stmt
                    .query_map(edge_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            ToolObservation {
                                call_id: String::new(),
                                turn_id: row.get(5)?,
                                harness: codex_provider_id(),
                                model: row.get(2)?,
                                timestamp: chrono::Utc
                                    .timestamp_millis_opt(row.get::<_, i64>(1)?)
                                    .single()
                                    .unwrap_or_default(),
                                kind: tool_kind_from_str(&row.get::<_, String>(3)?),
                                name: String::new(),
                                namespace: None,
                                providers: Vec::new(),
                                effective_tools: Vec::new(),
                                target: row.get(6)?,
                                resource_id: None,
                                origin: ToolOrigin::from_str_or_unknown(&row.get::<_, String>(9)?),
                                shell_family: None,
                                language: None,
                                outcome: tool_outcome_from_str(&row.get::<_, String>(4)?),
                                duration_ms: row
                                    .get::<_, Option<i64>>(7)?
                                    .map(|value| value as u64),
                                output_bytes: row.get::<_, i64>(8)? as u64,
                            },
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    edge_tools_by_key.entry(row.0).or_default().push(row.1);
                }

                let mut stmt = connection.prepare(&format!(
                    "SELECT session_key, timestamp_ms, dimension_kind, dimension_value, outcome, output_bytes, duration_ms
                     FROM durable_tool_dimension_events WHERE session_key IN ({in_clause}) AND ({edge_predicate})
                     ORDER BY timestamp_ms"
                ))?;
                for row in stmt
                    .query_map(edge_refs.as_slice(), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            DimensionEdgeEvent {
                                timestamp_ms: row.get::<_, i64>(1)?,
                                dimension_kind: row.get::<_, String>(2)?,
                                dimension_value: row.get::<_, String>(3)?,
                                outcome: tool_outcome_from_str(&row.get::<_, String>(4)?),
                                output_bytes: row.get::<_, i64>(5)? as u64,
                                duration_ms: row
                                    .get::<_, Option<i64>>(6)?
                                    .map(|value| value as u64),
                            },
                        ))
                    })?
                    .collect_bounded(Some(control))?
                {
                    edge_dims_by_key.entry(row.0).or_default().push(row.1);
                }
            }

            let empty_tokens = Vec::new();
            let empty_tools = Vec::new();
            let empty_chains = Vec::new();
            let empty_dims = Vec::new();
            let empty_findings = Vec::new();
            let empty_edge_tokens = Vec::new();
            let empty_edge_tools = Vec::new();
            let empty_edge_dims = Vec::new();

            for key in chunk {
                let token_rows = token_by_key.get(key).unwrap_or(&empty_tokens);
                let tool_rows = tool_by_key.get(key).unwrap_or(&empty_tools);
                let chain_rows = chain_by_key.get(key).unwrap_or(&empty_chains);
                let dimension_rows = dim_by_key.get(key).unwrap_or(&empty_dims);
                let findings = finding_by_key.get(key).unwrap_or(&empty_findings);
                let edge_tokens = edge_tokens_by_key.get(key).unwrap_or(&empty_edge_tokens);
                let edge_tools = edge_tools_by_key.get(key).unwrap_or(&empty_edge_tools);
                let edge_dimensions = edge_dims_by_key.get(key).unwrap_or(&empty_edge_dims);

                for (window_index, ((from_ms, to_ms), plan)) in
                    window_ms.iter().zip(&plans).enumerate()
                {
                    let range = compute_range_totals(
                        *from_ms,
                        *to_ms,
                        plan,
                        token_rows,
                        tool_rows,
                        chain_rows,
                        edge_tokens,
                        edge_tools,
                        findings,
                        dimension_rows,
                        edge_dimensions,
                    );
                    if crate::commands::range_has_data(&range) {
                        out[window_index].insert(key.clone(), range);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Source metadata only; never deserializes retained message snapshots.
    pub(crate) fn transcript_sources(
        &self,
        session_key: &str,
    ) -> Result<Option<crate::transcript::TranscriptSources>> {
        let connection = self.connection()?;
        let known: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM durable_sessions WHERE session_key = ?1)",
            [session_key],
            |row| row.get(0),
        )?;
        if !known {
            return Ok(None);
        }
        let ambiguous: bool = connection.query_row(
            "SELECT collision FROM durable_sessions WHERE session_key = ?1",
            [session_key],
            |row| row.get(0),
        )?;
        let mut statement = connection.prepare(
            "SELECT l.path, l.artifact_key, a.identity_key FROM source_locations l JOIN source_artifacts a USING(artifact_key) WHERE l.session_key = ?1 ORDER BY l.present DESC, l.path LIMIT 9",
        )?;
        let sources = statement
            .query_map([session_key], |row| {
                Ok(crate::transcript::TranscriptSource {
                    path: row.get(0)?,
                    source_id: row.get(1)?,
                    identity: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let limited = sources.len() > 8;
        Ok(Some(crate::transcript::TranscriptSources {
            locations: sources.into_iter().take(8).collect(),
            limited,
            ambiguous,
        }))
    }

    /// Sessions whose ledger facts cannot be trusted (an overlay advanced
    /// their snapshot while an observe failure left facts behind). Survives
    /// restarts, unlike the in-process stale set.
    pub fn dirty_session_keys(&self) -> Result<Vec<String>> {
        let connection = self.connection()?;
        let mut query = connection
            .prepare("SELECT session_key FROM durable_sessions WHERE ledger_dirty = 1")?;
        let keys = query
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(keys)
    }

    /// Streams every archived session to `on_session`, one at a time,
    /// instead of materializing the whole corpus into a `Vec<StoredSession>`
    /// first. This is what [`AppState::hydrate_history`] uses (a field
    /// recording found #139's fix changed what stayed *resident* after
    /// hydration but not what got *allocated* during it: the pre-#139-shape
    /// intermediate `Vec<StoredSession>` this function used to build still
    /// peaked at O(corpus) — every session's full content, deserialized,
    /// live at once — before a caller could drop any of it; on a 2+ GB real
    /// corpus that single peak is enough that Windows never gives the
    /// working set back). `on_session` is called once per session, in the
    /// same `last_seen_at_ms DESC, session_key` order [`Self::load_sessions`]
    /// returns; the caller decides what to keep (`AppState` projects each
    /// one to a `ResidentSession` and drops the full `Session` before the
    /// next row is even fetched), so peak allocation here is O(one session)
    /// rather than O(corpus).
    ///
    /// Locations are still batched into one map for the whole corpus up
    /// front: unlike `session_json`, `source_locations` rows are small
    /// (paths and timestamps, no session content), so holding all of them
    /// at once does not reproduce the problem above. The snapshot walk is a
    /// single `LEFT JOIN` query ordered the same way the old two-query
    /// (keys, then snapshots-by-key) shape produced, so a `durable_sessions`
    /// row with no matching current snapshot — an invariant violation — is
    /// still a loud per-key error instead of a silently skipped row.
    pub fn stream_sessions(
        &self,
        mut on_session: impl FnMut(StoredSession),
    ) -> Result<HydrationStats> {
        let connection = self.connection()?;
        self.check_session_count(&connection)?;

        let mut location_statement = connection.prepare(
            "SELECT session_key, path, present, first_seen_at_ms, last_seen_at_ms
             FROM source_locations ORDER BY session_key, path",
        )?;
        let mut locations_by_key: HashMap<String, Vec<SourceLocation>> = HashMap::new();
        let mut rows = location_statement.query([])?;
        while let Some(row) = rows.next()? {
            self.check_query()?;
            if let Some(control) = &self.query_control {
                control.consume_row()?;
            }
            let key: String = row.get(0)?;
            locations_by_key
                .entry(key)
                .or_default()
                .push(SourceLocation {
                    path: row.get(1)?,
                    present: row.get(2)?,
                    first_seen_at_ms: row.get(3)?,
                    last_seen_at_ms: row.get(4)?,
                });
        }
        drop(rows);
        drop(location_statement);

        let mut snapshot_statement = connection.prepare(
            "SELECT d.session_key, d.identity_key, d.first_event_fingerprint, d.collision, s.session_json,
                    d.thread_name_overlay_set, d.thread_name_overlay, d.lifecycle
             FROM durable_sessions d
             LEFT JOIN session_snapshots s
               ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             ORDER BY d.last_seen_at_ms DESC, d.session_key",
        )?;
        let mut rows = snapshot_statement.query([])?;
        let mut stats = HydrationStats::default();
        while let Some(row) = rows.next()? {
            self.check_query()?;
            if let Some(control) = &self.query_control {
                control.consume_row()?;
                let bytes = row.get_ref(4)?.as_bytes()?.len();
                control.consume_snapshot_bytes(bytes)?;
            }
            let key: String = row.get(0)?;
            let identity_key: String = row.get(1)?;
            let first_event_fingerprint: String = row.get(2)?;
            let collision: bool = row.get(3)?;
            let raw: Option<Vec<u8>> = row.get(4)?;
            let thread_name_overlay_set: bool = row.get(5)?;
            let thread_name_overlay: Option<String> = row.get(6)?;
            let raw = raw.ok_or_else(|| anyhow!("missing durable session snapshot for {key}"))?;
            stats.bytes += raw.len() as u64;
            let mut session: Session = serde_json::from_slice(&raw)
                .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
            drop(raw);
            apply_thread_name_overlay(&mut session, thread_name_overlay_set, thread_name_overlay);
            let locations = locations_by_key.remove(&key).unwrap_or_default();
            let available = locations.iter().any(|location| location.present);
            session.storage_id = key.clone();
            session.lifecycle = lifecycle::decode_lifecycle(&row.get::<_, String>(7)?)?;
            session.source_availability = if available {
                SourceAvailability::Present
            } else {
                SourceAvailability::Missing
            };
            if let Some(location) = locations
                .iter()
                .filter(|location| location.present)
                .max_by_key(|location| location.last_seen_at_ms)
                .or_else(|| {
                    locations
                        .iter()
                        .max_by_key(|location| location.last_seen_at_ms)
                })
            {
                session.file_path = location.path.clone();
            }
            stats.sessions += 1;
            on_session(StoredSession {
                key,
                identity_key,
                first_event_fingerprint,
                available,
                collision,
                locations,
                session,
            });
        }
        Ok(stats)
    }

    /// Collects [`Self::stream_sessions`] into a `Vec<StoredSession>` —
    /// reintroducing the O(corpus) peak allocation `stream_sessions` exists
    /// to avoid. Kept only for tests that need to inspect every archived
    /// session's content at once (golden-ledger equality, structural
    /// invariants); production code must not add a new caller of this —
    /// [`AppState::hydrate_history`] uses `stream_sessions` directly for
    /// exactly this reason.
    #[cfg(test)]
    pub fn load_sessions(&self) -> Result<Vec<StoredSession>> {
        let mut out = Vec::new();
        self.stream_sessions(|session| out.push(session))?;
        Ok(out)
    }

    /// Like [`Self::load_sessions`], but also reports the pass's shape
    /// (issue #139): total sessions and total raw snapshot bytes
    /// deserialized, so a recording can distinguish "more sessions" from
    /// "bigger sessions" as an explanation for hydration cost. Test-only for
    /// the same reason as `load_sessions`; production hydration reads
    /// `HydrationStats` off `stream_sessions`'s own return value instead of
    /// collecting a `Vec` to measure it.
    #[cfg(test)]
    pub fn load_sessions_with_stats(&self) -> Result<(Vec<StoredSession>, HydrationStats)> {
        let mut out = Vec::new();
        let stats = self.stream_sessions(|session| out.push(session))?;
        Ok((out, stats))
    }

    pub fn stats(&self) -> Result<HistoryStats> {
        let connection = self.connection()?;
        let sessions = count(&connection, "SELECT COUNT(*) FROM durable_sessions")?;
        let available_sessions = count(
            &connection,
            "SELECT COUNT(DISTINCT session_key) FROM source_locations WHERE present = 1",
        )?;
        let locations = count(&connection, "SELECT COUNT(*) FROM source_locations")?;
        let token_events = count(&connection, "SELECT COUNT(*) FROM durable_token_events")?;
        let collisions = count(
            &connection,
            "SELECT COUNT(*) FROM durable_sessions WHERE collision = 1",
        )?;
        Ok(HistoryStats {
            sessions,
            available_sessions,
            locations,
            token_events,
            collisions,
        })
    }

    /// Loads one archived session by durable key. `pub(crate)` so
    /// `AppState::finish_history_scan` (a different module) can refresh just
    /// the sessions [`Self::finish_scan`] reports as changed, instead of
    /// [`Self::load_sessions`]'s whole-corpus reload (issue #132/#140), and
    /// so `AppState::full_session`/`full_sessions` (issue #139) can load one
    /// session's full content on demand for `get_session_details` and
    /// friends now that `AppState.sessions` keeps only summaries resident.
    /// Uses [`Self::open_reader`] rather than the shared writer mutex: this
    /// is now on a live user-facing read path (a session-detail click) that
    /// must not queue behind an in-progress bulk-scan write.
    pub(crate) fn load_one(&self, key: &str) -> Result<StoredSession> {
        let connection = self.open_reader()?;
        self.check_snapshot_size(&connection, key)?;
        load_one_controlled(&connection, key, self.query_control.as_ref())
    }

    fn check_snapshot_size(&self, connection: &Connection, key: &str) -> Result<()> {
        if let Some(control) = &self.query_control {
            let bytes: i64 = connection.query_row("SELECT length(s.session_json) FROM durable_sessions d JOIN session_snapshots s ON s.session_key = d.session_key AND s.version = d.current_snapshot_version WHERE d.session_key = ?1", [key], |row| row.get(0))?;
            control.consume_snapshot_bytes(bytes.try_into()?)?;
        }
        Ok(())
    }

    /// Batched variant of [`Self::load_one`] (issue #139): opens one reader
    /// connection and reuses it across every key, instead of one connection
    /// per key — the same reasoning [`Self::range_totals_multi`] already
    /// established for a multi-key read path. Best-effort per key: a key
    /// with no current row (for example a concurrent removal) is skipped
    /// with a warning rather than failing the whole batch, mirroring
    /// `AppState::finish_history_scan`'s existing per-key reload tolerance.
    /// Callers that must distinguish "some keys could not be loaded" from
    /// "nothing was asked for" compare the result's length against `keys`.
    pub(crate) fn load_many(&self, keys: &[String]) -> Result<Vec<StoredSession>> {
        self.check_query()?;
        if self
            .query_control
            .as_ref()
            .is_some_and(|control| keys.len() > control.max_sessions)
        {
            bail!("query session limit exceeded");
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.open_reader()?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            self.check_query()?;
            self.check_snapshot_size(&connection, key)?;
            match load_one_controlled(&connection, key, self.query_control.as_ref()) {
                Ok(stored) => out.push(stored),
                Err(error) => {
                    if self.query_control.is_some() {
                        return Err(
                            error.context("query could not read a complete session snapshot")
                        );
                    }
                    tracing::warn!("could not load durable session {} in batch: {}", key, error);
                }
            }
        }
        Ok(out)
    }

    fn connection(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.check_query()?;
        self.connection
            .lock()
            .map_err(|_| anyhow!("history-store connection lock poisoned"))
    }

    /// A fresh, independent connection to the same WAL-mode database file,
    /// for read-only call sites that must not queue behind the shared writer
    /// mutex (issue #132; `range_totals_multi` established this pattern
    /// before this change). WAL permits a reader connection to proceed
    /// concurrently with an in-progress writer transaction on `self.connection`.
    fn open_reader(&self) -> Result<QueryReader<'_>> {
        self.check_query()?;
        // Each headless request owns its own read-only store. Reusing its
        // validated transaction keeps keys, metadata and range totals on one
        // snapshot even when a desktop writer commits between helper calls.
        if self.query_control.is_some() {
            return Ok(QueryReader::Shared(self.connection()?));
        }
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("could not open history reader {}", self.path.display()))?;
        configure_query_reader(&connection, self.query_control.as_ref())?;
        if self.query_control.is_some() {
            validate_query_ledger(&connection)?;
        }
        Ok(QueryReader::Independent(connection))
    }
}

fn configure_query_reader(connection: &Connection, control: Option<&QueryControl>) -> Result<()> {
    connection.busy_timeout(control.map_or(Duration::from_secs(5), |c| {
        c.remaining().min(Duration::from_millis(50))
    }))?;
    if let Some(control) = control {
        let control = control.clone();
        connection.progress_handler(1000, Some(move || control.check().is_err()))?;
    }
    // A compound range query must see one committed snapshot across its facts
    // and rollups. Dropping the read connection rolls this transaction back.
    connection.execute_batch("BEGIN DEFERRED")?;
    Ok(())
}

fn validate_query_ledger(connection: &Connection) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        bail!("history schema {version} is newer than supported schema {SCHEMA_VERSION}; update Odometer before querying");
    }
    if version != SCHEMA_VERSION {
        bail!("history schema {version} is not supported by this read-only query; open the desktop to prepare schema {SCHEMA_VERSION}");
    }
    if rollups_are_stale(connection)? {
        bail!("history rollups are still preparing; open the desktop to finish recovery");
    }
    let dirty: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM durable_sessions WHERE ledger_dirty = 1)",
        [],
        |row| row.get(0),
    )?;
    if dirty {
        bail!("history contains unreconciled usage; open the desktop to finish recovery");
    }
    Ok(())
}

trait QueryRowsExt<T>: Iterator<Item = rusqlite::Result<T>> + Sized {
    fn collect_bounded(self, control: Option<&QueryControl>) -> Result<Vec<T>> {
        let mut out = Vec::new();
        for row in self {
            if let Some(control) = control {
                control.consume_row()?;
            }
            out.push(row?);
        }
        Ok(out)
    }
}
impl<T, I: Iterator<Item = rusqlite::Result<T>>> QueryRowsExt<T> for I {}

/// A source location has the same identity rules as the live path overlay:
/// notify and scanners may disagree on separators, verbatim prefixes, and
/// (on Windows) casing. Persist the normalized location key so an observe and
/// a later remove always address the same durable record.
fn source_path_key(path: &Path) -> String {
    crate::paths::normalized_path_key(path, false)
}

/// Hour-bucket grain shared by the write path (rollup maintenance), the v4
/// migration's SQL backfill, and the read path's bucket-range math. Plain
/// truncating division, matching SQLite's integer `/`; realistic timestamps
/// are always non-negative so this never needs `div_euclid`.
fn hour_bucket(timestamp_ms: i64) -> i64 {
    timestamp_ms / HOUR_MS
}

/// Rollup grouping columns (model/tier/turn/target) use an empty string, not
/// SQL NULL, as the "absent" sentinel: a `UNIQUE INDEX` treats every NULL as
/// distinct, which would silently defeat upsert accumulation for the
/// unattributed-event bucket. Real values are never empty (parsers only ever
/// produce `None` or a genuine identifier), so the sentinel cannot collide.
fn key_sentinel(value: Option<&str>) -> &str {
    value.unwrap_or("")
}

fn sentinel_to_option(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

/// One `[from, to]` window decomposed into a whole-hour range servable
/// entirely from rollups, plus the (at most two) millisecond sub-ranges at
/// its ends that still need exact per-event reads. A window that does not
/// fully contain any hour bucket — a genuinely sub-hour query, or one that
/// lands entirely between two hour starts — has no rollup-coverable range at
/// all; its whole span becomes the sole edge.
struct WindowPlan {
    full_buckets: Option<(i64, i64)>,
    edges: Vec<(i64, i64)>,
}

fn plan_window(from_ms: Option<i64>, to_ms: Option<i64>) -> WindowPlan {
    if let (Some(from_ms), Some(to_ms)) = (from_ms, to_ms) {
        if from_ms > to_ms {
            return WindowPlan {
                full_buckets: None,
                edges: Vec::new(),
            };
        }
    }
    // The first bucket entirely at-or-after `from`, and the last bucket
    // entirely at-or-before `to` (both inclusive bounds, matching
    // `Session::range_totals_multi`'s own event comparisons).
    let first_full = from_ms.map(|from_ms| {
        if from_ms % HOUR_MS == 0 {
            from_ms / HOUR_MS
        } else {
            from_ms / HOUR_MS + 1
        }
    });
    let last_full = to_ms.map(|to_ms| {
        if (to_ms + 1) % HOUR_MS == 0 {
            to_ms / HOUR_MS
        } else {
            to_ms / HOUR_MS - 1
        }
    });
    if let (Some(first), Some(last)) = (first_full, last_full) {
        if first > last {
            return WindowPlan {
                full_buckets: None,
                edges: vec![(from_ms.unwrap(), to_ms.unwrap())],
            };
        }
    }
    let mut edges = Vec::new();
    if let (Some(from_ms), Some(first)) = (from_ms, first_full) {
        let boundary = first * HOUR_MS;
        if boundary > from_ms {
            edges.push((from_ms, boundary - 1));
        }
    }
    if let (Some(to_ms), Some(last)) = (to_ms, last_full) {
        let boundary = (last + 1) * HOUR_MS;
        if boundary <= to_ms {
            edges.push((boundary, to_ms));
        }
    }
    WindowPlan {
        full_buckets: Some((
            first_full.unwrap_or(i64::MIN),
            last_full.unwrap_or(i64::MAX),
        )),
        edges,
    }
}

/// Internal column names only; all range values remain bound parameters.
fn interval_predicate_sql_from(column: &str, ranges: &[(i64, i64)], start_param: usize) -> String {
    if ranges.is_empty() {
        return "0".into();
    }
    (0..ranges.len())
        .map(|index| {
            format!(
                "({column} BETWEEN ?{} AND ?{})",
                index * 2 + start_param,
                index * 2 + start_param + 1
            )
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn chunk_interval_params(keys: &[String], ranges: &[(i64, i64)]) -> Vec<Box<dyn rusqlite::ToSql>> {
    let mut params: Vec<Box<dyn rusqlite::ToSql>> =
        Vec::with_capacity(keys.len() + ranges.len() * 2);
    for key in keys {
        params.push(Box::new(key.clone()));
    }
    for (from, to) in ranges {
        params.push(Box::new(*from));
        params.push(Box::new(*to));
    }
    params
}

/// Merges one session's hour-bucket rollup rows with its exact sub-hour edge
/// events into the `RangeTotals` for one window. The additive fields are
/// plain sums; `mutation_targets`/`one_shot_mutations`/`retry_count` are
/// always derived from merged `(turn_id, target)` chain counts via
/// `telemetry::mutation_chain_fields`, never summed across buckets, so a
/// chain that straddles a bucket or day boundary is still counted exactly
/// once. `token_rows`/`tool_rows`/`chain_rows` hold rollup rows in the union of
/// the batch's complete-hour windows; `edge_tokens`/`edge_tools`
/// hold the pooled edge events for every window in the batch, so a row that
/// belongs to a *different* window's edge but happens to fall inside *this*
/// window's full-bucket range is excluded — it is already counted via that
/// bucket's rollup row.
#[allow(clippy::too_many_arguments)]
fn compute_range_totals(
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    plan: &WindowPlan,
    token_rows: &[(i64, String, String, TokenTotals)],
    tool_rows: &[(i64, String, ToolMetrics)],
    chain_rows: &[(i64, String, String, String, u64)],
    edge_tokens: &[TokenHistoryPoint],
    edge_tools: &[ToolObservation],
    findings: &[OptimizationFinding],
    dimension_rollup_rows: &[(i64, String, String, ToolDimensionMetrics)],
    edge_dimension_events: &[DimensionEdgeEvent],
) -> RangeTotals {
    let in_bucket_range = |bucket: i64| {
        plan.full_buckets
            .is_some_and(|(first, last)| bucket >= first && bucket <= last)
    };
    let in_window =
        |ms: i64| from_ms.is_none_or(|from| ms >= from) && to_ms.is_none_or(|to| ms <= to);

    let mut tokens = TokenTotals::default();
    let mut bucket_map: BTreeMap<(String, Option<String>), TokenTotals> = BTreeMap::new();
    for (bucket, model, tier, delta) in token_rows {
        if !in_bucket_range(*bucket) {
            continue;
        }
        tokens += delta;
        if !model.is_empty() {
            *bucket_map
                .entry((model.clone(), sentinel_to_option(tier)))
                .or_default() += delta;
        }
    }
    for point in edge_tokens {
        let ms = point.timestamp.timestamp_millis();
        if !in_window(ms) || in_bucket_range(hour_bucket(ms)) {
            continue;
        }
        tokens += &point.delta;
        if let Some(model) = &point.model {
            *bucket_map
                .entry((model.clone(), point.service_tier.clone()))
                .or_default() += &point.delta;
        }
    }
    let mut buckets: Vec<TierBucket> = bucket_map
        .into_iter()
        .map(|((model, service_tier), tokens)| TierBucket {
            model,
            service_tier,
            tokens,
        })
        .collect();
    buckets.sort_by(|a, b| {
        a.model
            .cmp(&b.model)
            .then_with(|| a.service_tier.cmp(&b.service_tier))
    });

    let mut all_counters = ToolMetrics::default();
    let mut by_model_counters: BTreeMap<String, ToolMetrics> = BTreeMap::new();
    let mut all_chain: HashMap<(String, String), u64> = HashMap::new();
    let mut by_model_chain: BTreeMap<String, HashMap<(String, String), u64>> = BTreeMap::new();

    for (bucket, model, counters) in tool_rows {
        if !in_bucket_range(*bucket) {
            continue;
        }
        all_counters.add_assign(counters);
        if !model.is_empty() {
            by_model_counters
                .entry(model.clone())
                .or_default()
                .add_assign(counters);
        }
    }
    for (bucket, model, turn, target, count) in chain_rows {
        if !in_bucket_range(*bucket) {
            continue;
        }
        *all_chain.entry((turn.clone(), target.clone())).or_insert(0) += *count;
        if !model.is_empty() {
            *by_model_chain
                .entry(model.clone())
                .or_default()
                .entry((turn.clone(), target.clone()))
                .or_insert(0) += *count;
        }
    }
    for item in edge_tools {
        let ms = item.timestamp.timestamp_millis();
        if !in_window(ms) || in_bucket_range(hour_bucket(ms)) {
            continue;
        }
        crate::telemetry::accumulate_observation(&mut all_counters, item);
        let is_mutation = item.kind == ToolKind::Mutation;
        let chain_key = (
            item.turn_id.clone().unwrap_or_default(),
            item.target.clone().unwrap_or_default(),
        );
        if is_mutation {
            *all_chain.entry(chain_key.clone()).or_insert(0) += 1;
        }
        if let Some(model) = &item.model {
            let entry = by_model_counters.entry(model.clone()).or_default();
            crate::telemetry::accumulate_observation(entry, item);
            if is_mutation {
                *by_model_chain
                    .entry(model.clone())
                    .or_default()
                    .entry(chain_key)
                    .or_insert(0) += 1;
            }
        }
    }

    let (mutation_targets, one_shot_mutations, retry_count) =
        crate::telemetry::mutation_chain_fields(all_chain.values().copied());
    all_counters.mutation_targets = mutation_targets;
    all_counters.one_shot_mutations = one_shot_mutations;
    all_counters.retry_count = retry_count;

    let mut tool_metrics_by_model = BTreeMap::new();
    for (model, mut counters) in by_model_counters {
        let (targets, one_shot, retry) = crate::telemetry::mutation_chain_fields(
            by_model_chain
                .get(&model)
                .into_iter()
                .flat_map(|chains| chains.values().copied()),
        );
        counters.mutation_targets = targets;
        counters.one_shot_mutations = one_shot;
        counters.retry_count = retry;
        tool_metrics_by_model.insert(model, counters);
    }

    let selected_findings: Vec<&OptimizationFinding> = findings
        .iter()
        .filter(|finding| match finding.timestamp {
            Some(timestamp) => in_window(timestamp.timestamp_millis()),
            None => from_ms.is_none() && to_ms.is_none(),
        })
        .collect();
    let optimization_findings_count = selected_findings.len() as u64;
    let optimization_summary = OptimizationSummary::from_findings(selected_findings);

    // Issue #44 open-set dimensions (mcp_server/shell_family/language):
    // whole-bucket rollup rows plus sub-hour edge facts, merged with the
    // same rollup/edge split every other dimension in this function uses.
    // `ToolDimensionMetrics`'s four counters are plain per-call sums with no
    // chain-derived field (see its doc comment), so — unlike
    // `mutation_targets`/`one_shot_mutations`/`retry_count` above — summing
    // rollup rows directly is always correct; there is nothing to
    // reconstruct from a merged chain map.
    let mut tool_dimensions: BTreeMap<String, BTreeMap<String, ToolDimensionMetrics>> =
        BTreeMap::new();
    for (bucket, kind, value, metrics) in dimension_rollup_rows {
        if !in_bucket_range(*bucket) {
            continue;
        }
        tool_dimensions
            .entry(kind.clone())
            .or_default()
            .entry(value.clone())
            .or_default()
            .add_assign(metrics);
    }
    for event in edge_dimension_events {
        if !in_window(event.timestamp_ms) || in_bucket_range(hour_bucket(event.timestamp_ms)) {
            continue;
        }
        let entry = tool_dimensions
            .entry(event.dimension_kind.clone())
            .or_default()
            .entry(event.dimension_value.clone())
            .or_default();
        crate::telemetry::accumulate_dimension_call(
            entry,
            event.outcome,
            event.output_bytes,
            event.duration_ms,
        );
    }
    // context_source has no fact/rollup table of its own: it is derived
    // purely from `tokens` above (already correctly rollup+edge merged),
    // via the same formula `Session::range_totals_multi` (the in-memory
    // oracle) uses.
    for (value, token_count) in crate::telemetry::context_source_breakdown(&tokens) {
        tool_dimensions
            .entry("context_source".to_owned())
            .or_default()
            .insert(
                value,
                ToolDimensionMetrics {
                    tokens: token_count,
                    ..Default::default()
                },
            );
    }

    RangeTotals {
        pricing: None,
        recorded_model_calls: None,
        tokens,
        buckets,
        tool_metrics: all_counters,
        tool_metrics_by_model,
        optimization_findings_count,
        optimization_summary,
        tool_dimensions,
    }
}

/// One sub-hour edge fact for an issue #44 open-set dimension
/// (`durable_tool_dimension_events`), pooled across every window in a batch
/// exactly like `edge_tokens`/`edge_tools` above.
#[derive(Debug, Clone)]
struct DimensionEdgeEvent {
    timestamp_ms: i64,
    dimension_kind: String,
    dimension_value: String,
    outcome: ToolOutcome,
    output_bytes: u64,
    duration_ms: Option<u64>,
}

/// True when `table` already has a column named `column`. Used to guard an
/// `ALTER TABLE ... ADD COLUMN` in a migration step that may run against a
/// table whose exact history (freshly created this call vs. pre-existing)
/// cannot be inferred reliably from the schema-version transition alone.
fn table_has_column(connection: &Transaction<'_>, table: &str, column: &str) -> Result<bool> {
    let count: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
        [column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// One step of the migration chain reported through `open_with_progress`'s
/// callback (#116), so a caller can drive a "preparing history" UI and
/// per-step performance instrumentation the same way `scanner::scan_all`
/// drives `scan-progress` — without `HistoryStore` knowing whether a
/// listener, a performance recorder, both, or neither is attached.
///
/// A step reports itself twice: once with `elapsed_ms: None` right before it
/// starts running (so a UI can show "step N of M" immediately), and once with
/// `elapsed_ms: Some(..)` right after its transaction commits. A step that
/// streams per-row work (currently only the v5->v6 project-identity
/// backfill) additionally reports `items_done`/`items_total` between those
/// two; every other step commits as one SQL statement and cannot report a
/// fraction without a second full pass, so those fields stay `None`.
#[derive(Debug, Clone)]
pub struct MigrationStepEvent {
    pub step: &'static str,
    pub step_index: u32,
    pub step_total: u32,
    pub from_version: i64,
    pub to_version: i64,
    pub elapsed_ms: Option<u64>,
    pub items_done: Option<usize>,
    pub items_total: Option<usize>,
}

impl MigrationStepEvent {
    fn started(step: &'static str, step_index: u32, step_total: u32, from: i64, to: i64) -> Self {
        Self {
            step,
            step_index,
            step_total,
            from_version: from,
            to_version: to,
            elapsed_ms: None,
            items_done: None,
            items_total: None,
        }
    }

    fn finished(
        step: &'static str,
        step_index: u32,
        step_total: u32,
        from: i64,
        to: i64,
        elapsed: Duration,
    ) -> Self {
        Self {
            step,
            step_index,
            step_total,
            from_version: from,
            to_version: to,
            elapsed_ms: Some(elapsed.as_millis() as u64),
            items_done: None,
            items_total: None,
        }
    }

    fn item_progress(
        step: &'static str,
        step_index: u32,
        step_total: u32,
        from: i64,
        to: i64,
        done: usize,
        total: usize,
    ) -> Self {
        Self {
            step,
            step_index,
            step_total,
            from_version: from,
            to_version: to,
            elapsed_ms: None,
            items_done: Some(done),
            items_total: Some(total),
        }
    }
}

/// The number of steps `migrate()` will actually run starting from
/// `from_version`, purely so a progress callback can report "step N of M"
/// before the first step starts. Mirrors `migrate()`'s own `if version == N`
/// / `if (A..=B).contains(&version)` gates in the same order; kept beside it
/// and covered by `migration_step_count_matches_steps_migrate_actually_runs`
/// so the two cannot silently drift apart.
fn migration_step_count(from_version: i64) -> u32 {
    if from_version == 0 {
        return 1;
    }
    let mut version = from_version;
    let mut steps = 0u32;
    if version == 1 {
        steps += 1;
        version = 2;
    }
    if (1..=2).contains(&version) {
        steps += 1;
        version = 3;
    }
    if version == 3 {
        steps += 1;
        version = 4;
    }
    if version == 4 {
        steps += 1;
        version = 5;
    }
    if version == 5 {
        steps += 1;
        version = 6;
    }
    if version == 6 {
        steps += 1;
        version = 7;
    }
    if version == 7 {
        steps += 1;
        version = 8;
    }
    if version == 8 {
        steps += 1;
        version = 9;
    }
    if version == 9 {
        steps += 1;
        version = 10;
    }
    if version == 10 {
        steps += 1;
        version = 11;
    }
    if version == 11 {
        steps += 1;
        version = 12;
    }
    if version == 12 {
        steps += 1;
        version = 13;
    }
    if version == 13 {
        steps += 1;
        version = 14;
    }
    if version == 14 {
        steps += 1;
        version = 15;
    }
    if version == 15 {
        steps += 1;
        version = 16;
    }
    if version == 16 {
        steps += 1;
        version = 17;
    }
    if version == 17 {
        steps += 1;
        version = 18;
    }
    if version == 18 {
        steps += 1;
    }
    steps
}

fn migrate(
    connection: &mut Connection,
    on_progress: &mut dyn FnMut(MigrationStepEvent),
) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        bail!("history store schema {version} is newer than this application supports");
    }
    let step_total = migration_step_count(version);
    let mut step_index = 0u32;
    if version == 0 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "fresh_install",
            step_index,
            step_total,
            0,
            SCHEMA_VERSION,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE TABLE history_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE durable_sessions (
               session_key TEXT PRIMARY KEY,
               identity_key TEXT NOT NULL,
               first_event_fingerprint TEXT NOT NULL,
               fingerprint_is_final INTEGER NOT NULL,
               collision INTEGER NOT NULL DEFAULT 0,
               current_snapshot_version INTEGER NOT NULL DEFAULT 0,
               current_snapshot_hash TEXT,
               created_at_ms INTEGER NOT NULL,
               last_seen_at_ms INTEGER NOT NULL,
               ledger_dirty INTEGER NOT NULL DEFAULT 0,
               project_key TEXT,
               project_label TEXT,
               project_provenance TEXT,
               project_source_directory TEXT,
               thread_name_overlay TEXT,
               thread_name_overlay_set INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX durable_sessions_identity_idx ON durable_sessions(identity_key);
             CREATE INDEX durable_sessions_project_idx ON durable_sessions(project_key);
             CREATE INDEX durable_sessions_last_seen_idx ON durable_sessions(last_seen_at_ms DESC, session_key);
             CREATE TABLE project_overrides (
               project_key TEXT PRIMARY KEY,
               display_label TEXT,
               canonical_project_key TEXT,
               updated_at_ms INTEGER NOT NULL
             );
             CREATE TABLE project_session_overrides (
               session_key TEXT PRIMARY KEY REFERENCES durable_sessions(session_key),
               project_key TEXT NOT NULL,
               updated_at_ms INTEGER NOT NULL
             );
             CREATE TABLE source_artifacts (
               artifact_key TEXT PRIMARY KEY,
               identity_key TEXT NOT NULL,
               first_event_fingerprint TEXT NOT NULL,
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               created_at_ms INTEGER NOT NULL,
               last_seen_at_ms INTEGER NOT NULL
             );
             CREATE TABLE source_locations (
               path TEXT PRIMARY KEY,
               artifact_key TEXT NOT NULL REFERENCES source_artifacts(artifact_key),
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               present INTEGER NOT NULL,
               first_seen_at_ms INTEGER NOT NULL,
               last_seen_at_ms INTEGER NOT NULL,
               seen_generation INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX source_locations_session_idx ON source_locations(session_key, present);
             CREATE TABLE session_snapshots (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               version INTEGER NOT NULL,
               format_version INTEGER NOT NULL,
               snapshot_hash TEXT NOT NULL,
               captured_at_ms INTEGER NOT NULL,
               session_json BLOB NOT NULL,
               PRIMARY KEY(session_key, version)
             );
             CREATE TABLE durable_token_events (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               event_key TEXT NOT NULL,
               event_index INTEGER NOT NULL,
               timestamp_ms INTEGER NOT NULL,
               model TEXT,
               service_tier TEXT,
               request_input_tokens INTEGER,
               cumulative_total_tokens INTEGER NOT NULL,
               input_tokens INTEGER NOT NULL,
               cached_input_tokens INTEGER NOT NULL,
               cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
               output_tokens INTEGER NOT NULL,
               reasoning_output_tokens INTEGER NOT NULL,
               total_tokens INTEGER NOT NULL,
               PRIMARY KEY(session_key, event_key)
             );
             CREATE INDEX durable_token_events_session_timestamp_idx ON durable_token_events(session_key, timestamp_ms);
             CREATE TABLE durable_tool_events (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               timestamp_ms INTEGER NOT NULL,
               model TEXT,
               kind TEXT NOT NULL,
               outcome TEXT NOT NULL,
               turn_id TEXT,
               target TEXT,
               duration_ms INTEGER,
               output_bytes INTEGER NOT NULL,
               origin TEXT NOT NULL DEFAULT 'unknown'
             );
             CREATE INDEX durable_tool_events_session_timestamp_idx ON durable_tool_events(session_key, timestamp_ms);
             CREATE TABLE durable_finding_events (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               timestamp_ms INTEGER,
               rule_id TEXT NOT NULL,
               severity TEXT NOT NULL,
               avoidable_calls INTEGER NOT NULL
             );
             CREATE INDEX durable_finding_events_session_idx ON durable_finding_events(session_key);"
        )?;
        transaction.execute_batch(ROLLUP_SCHEMA_SQL)?;
        install_cache_duration_schema(&transaction)?;
        transaction.execute_batch(DIMENSION_SCHEMA_SQL)?;
        lifecycle::install_schema(&transaction)?;
        organization::install_schema(&transaction)?;
        crate::workflow::lifecycle::install_schema(&transaction)?;
        organization::install_outcome_schema(&transaction)?;
        curated::install_schema(&transaction)?;
        experiments::install_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', ?1)",
            [SCHEMA_VERSION.to_string()],
        )?;
        transaction.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "fresh_install",
            step_index,
            step_total,
            0,
            SCHEMA_VERSION,
            started.elapsed(),
        ));
    }
    if version == 1 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v1_to_v2_request_input_tokens",
            step_index,
            step_total,
            1,
            2,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "ALTER TABLE durable_token_events ADD COLUMN request_input_tokens INTEGER;
             INSERT INTO history_meta(key, value) VALUES('schema_version', '2')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 2;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v1_to_v2_request_input_tokens",
            step_index,
            step_total,
            1,
            2,
            started.elapsed(),
        ));
    }
    if (1..=2).contains(&version) {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v1v2_to_v3_tool_finding_facts",
            step_index,
            step_total,
            version,
            3,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE TABLE durable_tool_events (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               timestamp_ms INTEGER NOT NULL,
               model TEXT,
               kind TEXT NOT NULL,
               outcome TEXT NOT NULL,
               turn_id TEXT,
               target TEXT,
               duration_ms INTEGER,
               output_bytes INTEGER NOT NULL,
               origin TEXT NOT NULL DEFAULT 'unknown'
             );
             CREATE INDEX durable_tool_events_session_timestamp_idx ON durable_tool_events(session_key, timestamp_ms);
             CREATE TABLE durable_finding_events (
               session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
               timestamp_ms INTEGER,
               rule_id TEXT NOT NULL,
               severity TEXT NOT NULL,
               avoidable_calls INTEGER NOT NULL
             );
             CREATE INDEX durable_finding_events_session_idx ON durable_finding_events(session_key);
             ALTER TABLE durable_sessions ADD COLUMN ledger_dirty INTEGER NOT NULL DEFAULT 0;",
        )?;
        // Backfill facts for every existing session from its current snapshot
        // so ledger-backed range queries cover historical data immediately.
        // A snapshot that no longer deserializes is skipped with a warning:
        // its facts repopulate on that session's next observe.
        {
            // Streamed: snapshots can serialize to megabytes each, so the
            // cursor row is the only blob resident at a time. Interleaved
            // inserts on other tables are safe while the cursor is open.
            let mut select = transaction.prepare(
                "SELECT d.session_key, s.session_json
                 FROM durable_sessions d JOIN session_snapshots s
                   ON s.session_key = d.session_key
                  AND s.version = d.current_snapshot_version",
            )?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let raw: Vec<u8> = row.get(1)?;
                match serde_json::from_slice::<Session>(&raw) {
                    Ok(session) => {
                        // Facts only: the rollup tables (#107) do not exist
                        // yet at this schema version, and the v3->v4 step
                        // right after this one populates them from these
                        // same facts via one SQL aggregate pass.
                        store_tool_event_facts(&transaction, &key, &session.tool_observations)?;
                        store_finding_events(&transaction, &key, &session.optimization_findings)?;
                    }
                    Err(error) => {
                        // NOTE: a skipped session only heals when its snapshot
                        // next changes (the observe hash gate); it stays
                        // fact-less until then and is undercounted by ledger
                        // aggregation. In practice a blob that fails here also
                        // fails observe-side deserialization and gets marked
                        // stale, routing it through memory.
                        tracing::warn!(
                            "could not backfill facts for {key}: snapshot did not deserialize: {error}"
                        );
                    }
                }
            }
        }
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '3')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 3;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v1v2_to_v3_tool_finding_facts",
            step_index,
            step_total,
            version,
            3,
            started.elapsed(),
        ));
    }
    // Re-read rather than trust the initial `version` local: the two blocks
    // above run only when the *original* version matched, so a database that
    // started at 1 or 2 has already been brought to 3 by the time execution
    // reaches here, in the same `migrate()` call.
    let version_before_rollups: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_rollups == 3 {
        // Adds the #107 hour-bucket rollups. Populated once here directly
        // from the existing normalized fact tables via SQL aggregation —
        // never by re-parsing transcripts or re-materializing full Session
        // snapshots. `timestamp_ms / HOUR_MS` matches the Rust `hour_bucket`
        // helper the write path and read path both use, and `COALESCE(...,
        // '')` matches `key_sentinel`'s empty-string stand-in for a missing
        // model/tier/turn/target so grouping here and later upserts agree.
        // `durable_token_events` does not have `cache_creation_input_tokens`
        // yet at this point in a fresh v3->v4 upgrade (the v4->v5 step below
        // adds it), so this backfill cannot and does not reference it;
        // `rollup_token_totals.cache_creation_input_tokens` keeps its schema
        // default of 0 here and is reconciled by the v4->v5 step instead.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v3_to_v4_rollup_backfill",
            step_index,
            step_total,
            3,
            4,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(ROLLUP_SCHEMA_SQL)?;
        transaction.execute_batch(
            "INSERT INTO rollup_token_totals(
               session_key, hour_bucket, model, service_tier,
               input_tokens, cached_input_tokens, output_tokens, reasoning_output_tokens, total_tokens)
             SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(service_tier, ''),
               SUM(input_tokens), SUM(cached_input_tokens), SUM(output_tokens),
               SUM(reasoning_output_tokens), SUM(total_tokens)
             FROM durable_token_events
             GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(service_tier, '');

             INSERT INTO rollup_tool_metrics(
               session_key, hour_bucket, model, calls, reads, searches, mutations, commands, other,
               successes, failures, unknown, duration_ms, output_bytes)
             SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''),
               COUNT(*),
               SUM(CASE WHEN kind = 'read' THEN 1 ELSE 0 END),
               SUM(CASE WHEN kind = 'search' THEN 1 ELSE 0 END),
               SUM(CASE WHEN kind = 'mutation' THEN 1 ELSE 0 END),
               SUM(CASE WHEN kind = 'command' THEN 1 ELSE 0 END),
               SUM(CASE WHEN kind = 'other' THEN 1 ELSE 0 END),
               SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END),
               SUM(CASE WHEN outcome = 'failure' THEN 1 ELSE 0 END),
               SUM(CASE WHEN outcome NOT IN ('success', 'failure') THEN 1 ELSE 0 END),
               SUM(COALESCE(duration_ms, 0)),
               SUM(output_bytes)
             FROM durable_tool_events
             GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, '');

             INSERT INTO rollup_mutation_chains(session_key, hour_bucket, model, turn_id, target, mutation_count)
             SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(turn_id, ''), COALESCE(target, ''), COUNT(*)
             FROM durable_tool_events
             WHERE kind = 'mutation'
             GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(turn_id, ''), COALESCE(target, '');",
        )?;
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '4')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 4;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v3_to_v4_rollup_backfill",
            step_index,
            step_total,
            3,
            4,
            started.elapsed(),
        ));
    }
    let version_before_cache_creation: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_cache_creation == 4 {
        // Cache-creation ("cache write") tokens are a normalized price
        // dimension distinct from cache reads (issue #42), layered on top of
        // the #107 rollup schema. Each `ALTER TABLE` is guarded by a direct
        // `pragma_table_info` check rather than inferred from *how* this
        // migrate() call reached version 4: `rollup_token_totals` already
        // carries the column when the v3->v4 step above just created it
        // fresh in this same call (`ROLLUP_SCHEMA_SQL` declares it), but a
        // real pre-#42 database that was already sitting at version 4 does
        // not have it on either table, and re-running `ALTER TABLE ADD
        // COLUMN` on a column that already exists is a hard SQLite error —
        // an inferred-from-path guard would be correct for every real
        // upgrade sequence but wrong the moment a database's tables don't
        // precisely match what that inference assumes.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v4_to_v5_cache_creation_backfill",
            step_index,
            step_total,
            4,
            5,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(
            &transaction,
            "durable_token_events",
            "cache_creation_input_tokens",
        )? {
            transaction.execute_batch(
                "ALTER TABLE durable_token_events
                   ADD COLUMN cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if !table_has_column(
            &transaction,
            "rollup_token_totals",
            "cache_creation_input_tokens",
        )? {
            transaction.execute_batch(
                "ALTER TABLE rollup_token_totals
                   ADD COLUMN cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        // Backfill via the same SQL `GROUP BY` shape the v3->v4 rollup
        // migration above uses: one aggregate pass over
        // `durable_token_events`, never by re-parsing transcripts or
        // materializing a `Session` in Rust (the ledger can hold millions of
        // token events). This always runs, unconditionally: it is a no-op
        // (every source row is 0) for genuinely historical data that never
        // recorded a cache-write count separately from ordinary input, but
        // it is exactly what reconciles `rollup_token_totals` when
        // `durable_token_events` already held real cache-creation data that
        // an earlier, narrower backfill pass could not have copied forward
        // (that column did not exist on either table at that point in the
        // migration sequence) — a `rollup_token_totals` row must not
        // silently keep serving a stale 0 in that case.
        transaction.execute_batch(
            "UPDATE rollup_token_totals
             SET cache_creation_input_tokens = agg.total
             FROM (
               SELECT session_key, timestamp_ms / 3600000 AS hour_bucket,
                      COALESCE(model, '') AS model, COALESCE(service_tier, '') AS service_tier,
                      SUM(cache_creation_input_tokens) AS total
               FROM durable_token_events
               GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(service_tier, '')
             ) AS agg
             WHERE rollup_token_totals.session_key = agg.session_key
               AND rollup_token_totals.hour_bucket = agg.hour_bucket
               AND rollup_token_totals.model = agg.model
               AND rollup_token_totals.service_tier = agg.service_tier;",
        )?;
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '5')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 5;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v4_to_v5_cache_creation_backfill",
            step_index,
            step_total,
            4,
            5,
            started.elapsed(),
        ));
    }
    let version_before_project_identity: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_project_identity == 5 {
        // Project identity (#41) is a *session*-level dimension: it lives on
        // `durable_sessions`, never on a per-event fact/rollup table, so it
        // deliberately does not touch `durable_token_events` or the
        // `rollup_*` tables and is exempt from the two-table rollup-dimension
        // invariant that governs those (see `AGENTS.md`). `project_overrides`
        // and `project_session_overrides` are a separate user-controlled
        // overlay (aliases/merges/splits) resolved at read time; they never
        // rewrite the auto-computed columns added here or any source
        // transcript, and are fully reversible by deleting the override row.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v5_to_v6_project_identity_backfill",
            step_index,
            step_total,
            5,
            6,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&transaction, "durable_sessions", "project_key")? {
            transaction.execute_batch(
                "ALTER TABLE durable_sessions ADD COLUMN project_key TEXT;
                 ALTER TABLE durable_sessions ADD COLUMN project_label TEXT;
                 ALTER TABLE durable_sessions ADD COLUMN project_provenance TEXT;
                 ALTER TABLE durable_sessions ADD COLUMN project_source_directory TEXT;
                 CREATE INDEX durable_sessions_project_idx ON durable_sessions(project_key);",
            )?;
        }
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS project_overrides (
               project_key TEXT PRIMARY KEY,
               display_label TEXT,
               canonical_project_key TEXT,
               updated_at_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS project_session_overrides (
               session_key TEXT PRIMARY KEY REFERENCES durable_sessions(session_key),
               project_key TEXT NOT NULL,
               updated_at_ms INTEGER NOT NULL
             );",
        )?;
        // Backfill every existing session's project identity. Unlike the
        // token/tool dimension backfills above, the source data
        // (`working_directory`) exists only inside each session's snapshot
        // JSON, not in a normalized per-event fact table — there is no SQL
        // `GROUP BY` that could compute it. This streams one session
        // snapshot at a time (mirroring the v1->v2 tool/finding-facts
        // backfill earlier in this function), so at most one snapshot blob
        // is resident at a time; it is bounded by session count, not event
        // count, so it stays cheap even on a multi-GB ledger.
        backfill_project_identities(
            &transaction,
            Some(&mut |done, total| {
                // Throttled like `scanner::scan_all`'s progress callback: the
                // endpoints plus every 100th session is smooth enough for a
                // UI without turning a multi-thousand-session backfill into
                // that many IPC events.
                if done == 1 || done == total || done % 100 == 0 {
                    on_progress(MigrationStepEvent::item_progress(
                        "v5_to_v6_project_identity_backfill",
                        step_index,
                        step_total,
                        5,
                        6,
                        done,
                        total,
                    ));
                }
            }),
        )?;
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '6')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 6;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v5_to_v6_project_identity_backfill",
            step_index,
            step_total,
            5,
            6,
            started.elapsed(),
        ));
    }
    let version_before_tool_origin: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_tool_origin == 6 {
        // Tool-origin (issue #44) is the first of the #44 normalized tool
        // dimensions to land on the durable ledger: a per-call `origin`
        // (core/mcp/provider) fact column plus four plain, additive
        // `rollup_tool_metrics` counters at the *existing*
        // `(session_key, hour_bucket, model)` grain — this backfill does not
        // change rollup cardinality. Guarded by `table_has_column` rather
        // than inferred from *how* this migrate() call reached version 6,
        // for the same reason the v4->v5 cache-creation step is: a fresh
        // upgrade from below 4 in this same call already created
        // `rollup_tool_metrics` with these columns via `ROLLUP_SCHEMA_SQL`
        // (the v3->v4 step above), while a real pre-#44 database that was
        // already sitting at version 6 has neither table's new column yet.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v6_to_v7_tool_origin_backfill",
            step_index,
            step_total,
            6,
            7,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&transaction, "durable_tool_events", "origin")? {
            transaction.execute_batch(
                "ALTER TABLE durable_tool_events
                   ADD COLUMN origin TEXT NOT NULL DEFAULT 'unknown';",
            )?;
        }
        for column in [
            "core_origin_calls",
            "mcp_origin_calls",
            "provider_origin_calls",
            "unknown_origin_calls",
        ] {
            if !table_has_column(&transaction, "rollup_tool_metrics", column)? {
                transaction.execute_batch(&format!(
                    "ALTER TABLE rollup_tool_metrics ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
                ))?;
            }
        }
        // Backfill via the same SQL `GROUP BY` shape the v3->v4 and v4->v5
        // migrations use: one aggregate pass over `durable_tool_events`,
        // never by re-parsing transcripts or materializing a `Session` in
        // Rust. `durable_tool_events.origin` is 'unknown' for every row that
        // predates this migration (the `ALTER TABLE ... DEFAULT 'unknown'`
        // above), so this backfill is a no-op that sets
        // `unknown_origin_calls = calls` for genuinely historical data —
        // never a fabricated 0 — while still correctly reconciling any
        // `rollup_tool_metrics` row this same migrate() call already created
        // with real per-origin counts, if a fresh v3->v4 upgrade ran earlier
        // in this call and a fact row already carried a real origin.
        transaction.execute_batch(
            "UPDATE rollup_tool_metrics
             SET core_origin_calls = agg.core,
                 mcp_origin_calls = agg.mcp,
                 provider_origin_calls = agg.provider,
                 unknown_origin_calls = agg.unknown
             FROM (
               SELECT session_key, timestamp_ms / 3600000 AS hour_bucket,
                      COALESCE(model, '') AS model,
                      SUM(CASE WHEN origin = 'core' THEN 1 ELSE 0 END) AS core,
                      SUM(CASE WHEN origin = 'mcp' THEN 1 ELSE 0 END) AS mcp,
                      SUM(CASE WHEN origin = 'provider' THEN 1 ELSE 0 END) AS provider,
                      SUM(CASE WHEN origin NOT IN ('core', 'mcp', 'provider') THEN 1 ELSE 0 END) AS unknown
               FROM durable_tool_events
               GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, '')
             ) AS agg
             WHERE rollup_tool_metrics.session_key = agg.session_key
               AND rollup_tool_metrics.hour_bucket = agg.hour_bucket
               AND rollup_tool_metrics.model = agg.model;",
        )?;
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '7')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 7;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v6_to_v7_tool_origin_backfill",
            step_index,
            step_total,
            6,
            7,
            started.elapsed(),
        ));
    }
    let version_before_tool_dimensions: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_tool_dimensions == 7 {
        // Issue #44's open-set dimensions (MCP server identity, shell
        // command family, language) get their own fact + rollup tables
        // (`DIMENSION_SCHEMA_SQL`) rather than `rollup_tool_metrics`
        // columns: unlike tool-origin's closed four-value set, these label
        // sets are unbounded or open-ended (see the constant's doc
        // comment). Both tables are brand new — `DIMENSION_SCHEMA_SQL` uses
        // `CREATE TABLE IF NOT EXISTS` throughout, so this is safe whether
        // or not this same migrate() call already created them at `version
        // == 0` (impossible to reach here in that case) or at some earlier
        // step (also impossible: no earlier step references them).
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v7_to_v8_tool_dimensions_backfill",
            step_index,
            step_total,
            7,
            8,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(DIMENSION_SCHEMA_SQL)?;
        // Backfill `durable_tool_dimension_events` from existing session
        // snapshots, one blob at a time (mirrors the v1->v3 fact backfill
        // and the v5->v6 project-identity backfill earlier in this
        // function) — never materializing every session's snapshot at
        // once. Only the `mcp_server` dimension can recover real historical
        // data this way: `providers` already existed on `ToolObservation`
        // before this migration, but `shell_family`/`language` are new
        // fields that a pre-existing snapshot's JSON simply does not carry
        // (they deserialize to `None` via serde defaults), so no
        // shell_family/language rows are backfilled for historical data —
        // consistent with "unavailable, not a fabricated zero": those two
        // dimensions repopulate from real data the next time each session
        // is reparsed, exactly like the v6->v7 tool-origin backfill's
        // `unknown_origin_calls` bucket for data it cannot recover either.
        {
            let mut select = transaction.prepare(
                "SELECT d.session_key, s.session_json
                 FROM durable_sessions d JOIN session_snapshots s
                   ON s.session_key = d.session_key
                  AND s.version = d.current_snapshot_version",
            )?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let raw: Vec<u8> = row.get(1)?;
                match serde_json::from_slice::<Session>(&raw) {
                    Ok(session) => {
                        store_tool_dimension_facts(&transaction, &key, &session.tool_observations)?;
                    }
                    Err(error) => {
                        tracing::warn!(
                            "could not backfill tool dimensions for {key}: snapshot did not \
                             deserialize: {error}"
                        );
                    }
                }
            }
        }
        // Second pass: one SQL aggregate over the fact rows just written,
        // never re-touching a Session or snapshot — the same shape the
        // v3->v4 rollup backfill uses.
        transaction.execute_batch(
            "INSERT INTO rollup_tool_dimensions(
               session_key, hour_bucket, dimension_kind, dimension_value, calls, failures, output_bytes, duration_ms)
             SELECT session_key, timestamp_ms / 3600000, dimension_kind, dimension_value,
               COUNT(*),
               SUM(CASE WHEN outcome = 'failure' THEN 1 ELSE 0 END),
               SUM(output_bytes),
               SUM(COALESCE(duration_ms, 0))
             FROM durable_tool_dimension_events
             GROUP BY session_key, timestamp_ms / 3600000, dimension_kind, dimension_value;",
        )?;
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '8')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 8;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v7_to_v8_tool_dimensions_backfill",
            step_index,
            step_total,
            7,
            8,
            started.elapsed(),
        ));
    }
    let version_before_last_seen_index: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_last_seen_index == 8 {
        // Issue #168: `stream_sessions`'s snapshot walk orders by
        // `d.last_seen_at_ms DESC, d.session_key` with no supporting index,
        // so SQLite builds a temporary B-tree to satisfy the ORDER BY. This
        // connection never sets `PRAGMA temp_store` (unlike scan_cache.rs's
        // connection, which does), so the sorter spills to disk-backed temp
        // pages, and — confirmed by varying `cache_size` alone, holding
        // payload constant — peak private memory scales with spilled PMA
        // count, not with `session_json` bytes: 2,952 MB measured against
        // the real 3.5 GB / 4,826-session corpus this issue measured
        // against, versus 36 MB with the ORDER BY removed entirely. This
        // index lets the query planner serve the ORDER BY directly from the
        // index instead of a temp B-tree. Verified by
        // `stream_sessions_query_plan_has_no_temp_btree_for_order_by`, which
        // asserts this from `EXPLAIN QUERY PLAN`'s actual output rather than
        // trusting the index's mere existence — an index that exists but is
        // not chosen by the planner is the real failure mode here, and it
        // looks identical to success from the outside. Row order is
        // unaffected: `stream_sessions_row_order_is_unchanged_by_the_index`
        // proves the exact same `StoredSession` sequence comes back with the
        // index present or absent, including under `last_seen_at_ms` ties.
        //
        // `CREATE INDEX IF NOT EXISTS` on an existing multi-GB
        // `durable_sessions` table is not instantaneous — see this PR's
        // description for the measured one-time cost against a
        // realistically-sized corpus — but it runs exactly once, on the
        // startup path, the same as every other migration step in this
        // function.
        //
        // No backfill: unlike every other step above, an index has no
        // historical data to reconcile.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v8_to_v9_last_seen_index",
            step_index,
            step_total,
            8,
            9,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE INDEX IF NOT EXISTS durable_sessions_last_seen_idx
               ON durable_sessions(last_seen_at_ms DESC, session_key);
             INSERT INTO history_meta(key, value) VALUES('schema_version', '9')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 9;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v8_to_v9_last_seen_index",
            step_index,
            step_total,
            8,
            9,
            started.elapsed(),
        ));
    }
    let version_before_thread_name_overlay: i64 =
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version_before_thread_name_overlay == 9 {
        // Issue #141: give `thread_name` a home outside `session_json`.
        //
        // The session-index overlay changes one short string per session,
        // but `thread_name` was durably stored *only* inside the snapshot
        // blob — so applying it meant reading a whole session out of the
        // ledger, deserializing it, patching one field, re-serializing, and
        // writing a fresh snapshot row. At field scale that is roughly 400
        // sessions x ~300 KB read plus the same again written, to change 400
        // short strings, and it showed up as the second-largest named
        // post-scan cost.
        //
        // Two columns rather than one, because a nullable column alone
        // cannot distinguish "no overlay recorded" from "the overlay says
        // this session has no name" — the session index legitimately
        // produces both, and collapsing them would silently resurrect a
        // deleted name.
        //
        // No backfill, deliberately. `thread_name_overlay_set = 0` means
        // "the snapshot's own value stands", which is exactly true for every
        // pre-existing row, so the migration is two O(1) `ALTER TABLE`
        // statements rather than a pass over a multi-GB table. The overlay
        // pass populates rows as it touches them.
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v9_to_v10_thread_name_overlay",
            step_index,
            step_total,
            9,
            10,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // SQLite has no `ADD COLUMN IF NOT EXISTS`, and adding a column that
        // is already there is a hard error rather than a no-op. Checking
        // first makes this step resumable: `PRAGMA user_version` and the
        // columns are committed together below, but a database that reached
        // one without the other (an interrupted or hand-repaired install)
        // must still migrate rather than fail every startup from then on.
        let already_added: bool = transaction.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('durable_sessions')
              WHERE name = 'thread_name_overlay'",
            [],
            |row| row.get(0),
        )?;
        if !already_added {
            transaction.execute_batch(
                "ALTER TABLE durable_sessions ADD COLUMN thread_name_overlay TEXT;
                 ALTER TABLE durable_sessions ADD COLUMN thread_name_overlay_set INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        transaction.execute_batch(
            "INSERT INTO history_meta(key, value) VALUES('schema_version', '10')
               ON CONFLICT(key) DO UPDATE SET value = excluded.value;
             PRAGMA user_version = 10;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v9_to_v10_thread_name_overlay",
            step_index,
            step_total,
            9,
            10,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 10 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v10_to_v11_retention",
            step_index,
            step_total,
            10,
            11,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        lifecycle::install_schema(&transaction)?;
        transaction.execute_batch("INSERT INTO history_meta(key,value) VALUES('schema_version','11') ON CONFLICT(key) DO UPDATE SET value=excluded.value; PRAGMA user_version=11;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v10_to_v11_retention",
            step_index,
            step_total,
            10,
            11,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 11 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v11_to_v12_organization",
            step_index,
            step_total,
            11,
            12,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        organization::install_schema(&transaction)?;
        transaction.execute_batch("INSERT INTO history_meta(key,value) VALUES('schema_version','12') ON CONFLICT(key) DO UPDATE SET value=excluded.value; PRAGMA user_version=12;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v11_to_v12_organization",
            step_index,
            step_total,
            11,
            12,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 12 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v12_to_v13_workflow",
            step_index,
            step_total,
            12,
            13,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::workflow::lifecycle::install_schema(&transaction)?;
        transaction.execute_batch("INSERT INTO history_meta(key,value) VALUES('schema_version','13') ON CONFLICT(key) DO UPDATE SET value=excluded.value; PRAGMA user_version=13;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v12_to_v13_workflow",
            step_index,
            step_total,
            12,
            13,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 13 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v13_to_v14_human_outcomes",
            step_index,
            step_total,
            13,
            14,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        organization::install_outcome_schema(&transaction)?;
        transaction.execute_batch("INSERT INTO history_meta(key,value) VALUES('schema_version','14') ON CONFLICT(key) DO UPDATE SET value=excluded.value; PRAGMA user_version=14;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v13_to_v14_human_outcomes",
            step_index,
            step_total,
            13,
            14,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 14 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v14_to_v15_curated_dataset",
            step_index,
            step_total,
            14,
            15,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        curated::install_schema(&transaction)?;
        transaction.execute_batch("UPDATE history_meta SET value='15' WHERE key='schema_version'; PRAGMA user_version=15;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v14_to_v15_curated_dataset",
            step_index,
            step_total,
            14,
            15,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 15 {
        step_index += 1;
        on_progress(MigrationStepEvent::started(
            "v15_to_v16_offline_comparisons",
            step_index,
            step_total,
            15,
            16,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        experiments::install_schema(&transaction)?;
        transaction.execute_batch("UPDATE history_meta SET value='16' WHERE key='schema_version'; PRAGMA user_version=16;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            "v15_to_v16_offline_comparisons",
            step_index,
            step_total,
            15,
            16,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 16 {
        step_index += 1;
        let label = "v16_to_v17_token_accounting";
        on_progress(MigrationStepEvent::started(
            label, step_index, step_total, 16, 17,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute("DELETE FROM rollup_token_totals", [])?;
        transaction.execute_batch(&token_rollup_insert("", false))?;
        // Old Codex projections with demonstrable missing/excess usage need source evidence.
        transaction.execute_batch(
            "UPDATE durable_sessions SET ledger_dirty = 1 WHERE session_key IN (
               SELECT s.session_key FROM session_summaries s
               JOIN session_snapshots p USING(session_key)
               WHERE p.format_version = 1 AND s.session_key GLOB 'codex:thread:*'
                 AND (COALESCE((SELECT SUM(r.total_tokens) FROM rollup_token_totals r WHERE r.session_key=s.session_key),0)
                       != json_extract(CAST(s.summary_json AS TEXT),'$.tokens_total.total_tokens')
                   OR COALESCE((SELECT SUM(b.value ->> '$.tokens.total_tokens')
                                  FROM json_each(CAST(s.summary_json AS TEXT),'$.buckets') b),0)
                       != json_extract(CAST(s.summary_json AS TEXT),'$.tokens_total.total_tokens'))
             );
             UPDATE history_meta SET value='17' WHERE key='schema_version'; PRAGMA user_version=17;",
        )?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            label,
            step_index,
            step_total,
            16,
            17,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 17 {
        step_index += 1;
        let label = "v17_to_v18_retained_token_plateaus";
        on_progress(MigrationStepEvent::started(
            label, step_index, step_total, 17, 18,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        plateau_repair::repair(&transaction)?;
        transaction.execute_batch("UPDATE history_meta SET value='18' WHERE key='schema_version'; PRAGMA user_version=18;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            label,
            step_index,
            step_total,
            17,
            18,
            started.elapsed(),
        ));
    }
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current == 18 {
        step_index += 1;
        let label = "v18_to_v19_cache_write_durations";
        on_progress(MigrationStepEvent::started(
            label, step_index, step_total, 18, 19,
        ));
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Earlier facts retain only the aggregate. SQLite's zero defaults keep
        // all old writes unclassified and are exactly the sums of the new fact
        // columns, without rewriting millions of already-correct rollup rows.
        // A reobserved source can enrich its matched facts with recorded durations.
        install_cache_duration_schema(&transaction)?;
        transaction.execute_batch("UPDATE history_meta SET value='19' WHERE key='schema_version'; PRAGMA user_version=19;")?;
        transaction.commit()?;
        on_progress(MigrationStepEvent::finished(
            label,
            step_index,
            step_total,
            18,
            19,
            started.elapsed(),
        ));
    }
    Ok(())
}

fn install_cache_duration_schema(transaction: &Transaction<'_>) -> Result<()> {
    for table in ["durable_token_events", "rollup_token_totals"] {
        for column in [
            "cache_creation_5m_input_tokens",
            "cache_creation_1h_input_tokens",
        ] {
            if !table_has_column(transaction, table, column)? {
                transaction.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
                ))?;
            }
        }
    }
    Ok(())
}

/// First pass of `backfill_project_identities`: gathers only session keys,
/// never a snapshot blob, so peak memory during this pass is bounded by
/// session count and key length, not by how large any snapshot is. Named so
/// `backfill_project_identity_selects_keys_before_any_snapshot_blob` can
/// assert its shape directly rather than needing a true peak-RSS
/// measurement, which is impractical in a unit test.
const BACKFILL_PROJECT_IDENTITY_KEYS_SQL: &str = "SELECT session_key FROM durable_sessions";

/// Per-session snapshot fetch used by the same backfill's loop body below:
/// scoped to exactly one session per query (`WHERE d.session_key = ?1`), so
/// at most one snapshot blob is resident at a time — never every session's
/// `session_json` collected into memory at once.
const BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL: &str = "SELECT s.session_json
                 FROM durable_sessions d JOIN session_snapshots s
                   ON s.session_key = d.session_key
                  AND s.version = d.current_snapshot_version
                 WHERE d.session_key = ?1";

/// Resolves and stores project identity for every durable session whose
/// current snapshot deserializes cleanly. A snapshot that fails to
/// deserialize is skipped with a warning, exactly like the v1->v2 fact
/// backfill: it heals the next time that session is observed.
///
/// Two things this deliberately avoids, both measured problems on a real
/// corpus (`AGENTS.md` notes full sessions running ~200 MB in aggregate; a
/// real ledger here holds thousands of sessions):
///
/// - It never materializes every session's snapshot blob at once. Only the
///   (short) session keys are collected up front; each iteration then fetches
///   *one* snapshot with a targeted single-row query. That query's cursor is
///   fully closed by the time the following `UPDATE durable_sessions` runs —
///   necessary because SQLite does not support writing to a table through an
///   open `SELECT` cursor spanning that same table on one connection, which
///   is exactly what running the `UPDATE` under the original all-rows cursor
///   would have done. Peak memory is bounded by one snapshot, not the whole
///   database.
/// - It never probes the filesystem/Git once per session. Repository and
///   workspace-marker discovery (`resolve_directory`) depends only on the
///   working directory, so it is resolved at most once per *distinct*
///   directory string and reused for every session sharing one — the same
///   ~30x reduction `commands::resolve_working_directories` already relies
///   on (124 distinct directories against 4,083 sessions on a real corpus).
///   A session with no working directory never reaches the cache at all.
fn backfill_project_identities(
    transaction: &Transaction<'_>,
    mut on_item: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<()> {
    let home = dirs::home_dir();

    let keys: Vec<String> = {
        let mut select = transaction.prepare(BACKFILL_PROJECT_IDENTITY_KEYS_SQL)?;
        let rows = select.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let total = keys.len();

    let mut directory_cache: HashMap<String, crate::project_identity::DirectoryResolution> =
        HashMap::new();

    for (index, key) in keys.into_iter().enumerate() {
        if let Some(callback) = on_item.as_deref_mut() {
            callback(index + 1, total);
        }
        let raw: Option<Vec<u8>> = transaction
            .query_row(
                BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL,
                [key.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            // No current snapshot recorded for this session; nothing to
            // backfill (it heals on its next observe).
            continue;
        };
        let session: Session = match serde_json::from_slice(&raw) {
            Ok(session) => session,
            Err(error) => {
                tracing::warn!(
                    "could not backfill project identity for {key}: snapshot did not deserialize: {error}"
                );
                continue;
            }
        };
        let identity = resolve_with_directory_cache(
            session.working_directory.as_deref(),
            &session.harness,
            &session.file_path,
            home.as_deref(),
            &mut directory_cache,
            crate::project_identity::resolve_directory,
        );
        transaction.execute(
            "UPDATE durable_sessions
             SET project_key = ?2, project_label = ?3, project_provenance = ?4, project_source_directory = ?5
             WHERE session_key = ?1",
            params![
                key,
                identity.as_ref().map(|i| i.project_key.as_str()),
                identity.as_ref().map(|i| i.label.as_str()),
                identity.as_ref().map(|i| i.provenance.as_str()),
                session.working_directory,
            ],
        )?;
    }
    Ok(())
}

/// Resolves one session's project identity against `cache`, calling
/// `resolve_directory` (the filesystem/Git-probing tier) only on a cache
/// miss for its exact working-directory string. Split out from
/// `backfill_project_identities` so the "at most one probe per distinct
/// directory" guarantee is directly testable with a counting stand-in for
/// `resolve_directory` instead of real repositories on disk — see
/// `resolving_many_sessions_probes_each_distinct_directory_at_most_once`.
fn resolve_with_directory_cache<F>(
    working_directory: Option<&str>,
    harness: &crate::provider::ProviderId,
    file_path: &str,
    home: Option<&Path>,
    cache: &mut HashMap<String, crate::project_identity::DirectoryResolution>,
    mut resolve_directory: F,
) -> Option<crate::project_identity::ProjectIdentity>
where
    F: FnMut(&str, Option<&Path>) -> crate::project_identity::DirectoryResolution,
{
    let directory = working_directory?;
    let resolution = cache
        .entry(directory.to_owned())
        .or_insert_with(|| resolve_directory(directory, home));
    Some(match &resolution.identity {
        Some(identity) => identity.clone(),
        None => crate::project_identity::resolve_fallback_identity(
            directory,
            &resolution.resolved,
            harness,
            file_path,
            home,
        ),
    })
}

/// Shared by both the fresh-database path (`version == 0`, already at the
/// latest schema) and the `version == 3` upgrade path, so the table shapes
/// can never drift between them.
const ROLLUP_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS rollup_token_totals (
      session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
      hour_bucket INTEGER NOT NULL,
      model TEXT NOT NULL DEFAULT '',
      service_tier TEXT NOT NULL DEFAULT '',
      input_tokens INTEGER NOT NULL DEFAULT 0,
      cached_input_tokens INTEGER NOT NULL DEFAULT 0,
      cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
      output_tokens INTEGER NOT NULL DEFAULT 0,
      reasoning_output_tokens INTEGER NOT NULL DEFAULT 0,
      total_tokens INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX IF NOT EXISTS rollup_token_totals_key_idx
      ON rollup_token_totals(session_key, hour_bucket, model, service_tier);
    CREATE TABLE IF NOT EXISTS rollup_tool_metrics (
      session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
      hour_bucket INTEGER NOT NULL,
      model TEXT NOT NULL DEFAULT '',
      calls INTEGER NOT NULL DEFAULT 0,
      reads INTEGER NOT NULL DEFAULT 0,
      searches INTEGER NOT NULL DEFAULT 0,
      mutations INTEGER NOT NULL DEFAULT 0,
      commands INTEGER NOT NULL DEFAULT 0,
      other INTEGER NOT NULL DEFAULT 0,
      successes INTEGER NOT NULL DEFAULT 0,
      failures INTEGER NOT NULL DEFAULT 0,
      unknown INTEGER NOT NULL DEFAULT 0,
      duration_ms INTEGER NOT NULL DEFAULT 0,
      output_bytes INTEGER NOT NULL DEFAULT 0,
      core_origin_calls INTEGER NOT NULL DEFAULT 0,
      mcp_origin_calls INTEGER NOT NULL DEFAULT 0,
      provider_origin_calls INTEGER NOT NULL DEFAULT 0,
      unknown_origin_calls INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX IF NOT EXISTS rollup_tool_metrics_key_idx
      ON rollup_tool_metrics(session_key, hour_bucket, model);
    CREATE TABLE IF NOT EXISTS rollup_mutation_chains (
      session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
      hour_bucket INTEGER NOT NULL,
      model TEXT NOT NULL DEFAULT '',
      turn_id TEXT NOT NULL DEFAULT '',
      target TEXT NOT NULL DEFAULT '',
      mutation_count INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX IF NOT EXISTS rollup_mutation_chains_key_idx
      ON rollup_mutation_chains(session_key, hour_bucket, model, turn_id, target);
";

/// Issue #44 open-set dimensions (MCP server identity, shell command
/// family, language) — a per-call fact table plus its hour-bucket rollup,
/// keyed by an open-ended `(dimension_kind, dimension_value)` pair rather
/// than flat `rollup_tool_metrics` columns, because these label sets are
/// unbounded (arbitrary MCP server names) or open-ended and growing (shell
/// families, languages), unlike the closed four-value tool-origin
/// dimension. A session that uses none of these contributes zero rows —
/// this does not multiply `rollup_tool_metrics`'s grain. Shared by the
/// fresh-database path (`version == 0`) and the v7->v8 migration step, so
/// the two can never drift, mirroring `ROLLUP_SCHEMA_SQL` immediately above.
/// `context_source` (the fourth issue #44 dimension) deliberately has no
/// table here: it is derived entirely from `TokenTotals`
/// (`telemetry::context_source_breakdown`), which is already correctly
/// rollup+edge merged by the existing `rollup_token_totals`/
/// `durable_token_events` machinery.
const DIMENSION_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS durable_tool_dimension_events (
      session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
      timestamp_ms INTEGER NOT NULL,
      model TEXT,
      dimension_kind TEXT NOT NULL,
      dimension_value TEXT NOT NULL,
      outcome TEXT NOT NULL,
      output_bytes INTEGER NOT NULL,
      duration_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS durable_tool_dimension_events_session_timestamp_idx
      ON durable_tool_dimension_events(session_key, timestamp_ms);
    CREATE TABLE IF NOT EXISTS rollup_tool_dimensions (
      session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
      hour_bucket INTEGER NOT NULL,
      dimension_kind TEXT NOT NULL,
      dimension_value TEXT NOT NULL,
      calls INTEGER NOT NULL DEFAULT 0,
      failures INTEGER NOT NULL DEFAULT 0,
      output_bytes INTEGER NOT NULL DEFAULT 0,
      duration_ms INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX IF NOT EXISTS rollup_tool_dimensions_key_idx
      ON rollup_tool_dimensions(session_key, hour_bucket, dimension_kind, dimension_value);
";

/// Resolves (or reuses) project identity onto `session` in place, and
/// persists it onto `durable_sessions` for `key`, which must already exist.
///
/// The previous durable value is reused whenever `working_directory` is
/// unchanged, so a filesystem/git probe does not run on every token-event
/// append for an already-classified session — only on first observation and
/// after a genuine working-directory change (a resumed session recorded
/// under a different `cwd`, for example).
fn apply_project_identity(
    transaction: &Transaction<'_>,
    key: &str,
    session: &mut Session,
) -> Result<()> {
    let current_directory = session.working_directory.clone();
    let (prev_key, prev_label, prev_provenance, prev_directory): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = transaction.query_row(
        "SELECT project_key, project_label, project_provenance, project_source_directory
         FROM durable_sessions WHERE session_key = ?1",
        [key],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if prev_key.is_some() && prev_directory == current_directory {
        session.project_key = prev_key;
        session.project_label = prev_label;
        session.project_provenance = prev_provenance
            .as_deref()
            .and_then(crate::project_identity::ProjectProvenance::parse);
        return Ok(());
    }
    let identity = crate::project_identity::resolve_project_identity(
        current_directory.as_deref(),
        &session.harness,
        &session.file_path,
        dirs::home_dir().as_deref(),
    );
    session.project_key = identity.as_ref().map(|i| i.project_key.clone());
    session.project_label = identity.as_ref().map(|i| i.label.clone());
    session.project_provenance = identity.as_ref().map(|i| i.provenance);
    transaction.execute(
        "UPDATE durable_sessions
         SET project_key = ?2, project_label = ?3, project_provenance = ?4, project_source_directory = ?5
         WHERE session_key = ?1",
        params![
            key,
            session.project_key,
            session.project_label,
            session.project_provenance.map(|p| p.as_str()),
            current_directory,
        ],
    )?;
    Ok(())
}

fn reconcile_session(
    transaction: &Transaction<'_>,
    path: &str,
    identity: &str,
    fingerprint: &str,
    fingerprint_is_final: bool,
    incoming: &Session,
    now: i64,
) -> Result<String> {
    // A provider identity plus its first event is not sufficient to merge two
    // transcripts: copied files may later diverge. Exact histories and prefix
    // histories are one lineage; a mismatch after their shared prefix is a
    // collision that must receive its own durable session.
    // A token count can precede the first task_started record in an
    // append-only rollout. Its first token is already final, but the later
    // first turn changes the fingerprint. This is the same source and the
    // same growing history, not a second provider session. Do not apply this
    // to a shorter/replaced transcript or a different source location.
    let prior_from_path: Option<(String, Vec<u8>, String, i64)> = transaction
        .query_row(
            "SELECT d.session_key, s.session_json, l.artifact_key, s.format_version
             FROM source_locations l JOIN durable_sessions d ON d.session_key = l.session_key
             JOIN source_artifacts a ON a.artifact_key = l.artifact_key AND a.session_key = d.session_key
             JOIN session_snapshots s ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             WHERE l.path = ?1 AND d.identity_key = ?2 AND d.fingerprint_is_final = 1
               AND d.first_event_fingerprint <> ?3",
            params![path, identity, fingerprint],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((key, raw, bound_artifact, format_version)) = prior_from_path {
        let stored: Session = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
        let gaining_first_turn = stored.turns.is_empty()
            && !incoming.turns.is_empty()
            && !stored.tokens_history.is_empty()
            && incoming.tokens_history.len() >= stored.tokens_history.len()
            && provisional_metadata_matches(incoming, &stored)
            && source_histories_match(incoming, &stored, format_version);
        let proved_response_upgrade = incoming.codex_usage_lineage.is_some()
            && format_version < CODEX_RESPONSE_SNAPSHOT_FORMAT
            && checkpoint_upgrade_covers_snapshot(incoming, &stored, format_version);
        if gaining_first_turn || proved_response_upgrade {
            transaction.execute(
                "UPDATE durable_sessions SET first_event_fingerprint = ?2, last_seen_at_ms = ?3 WHERE session_key = ?1",
                params![key, fingerprint, now],
            )?;
            transaction.execute(
                "UPDATE source_artifacts SET first_event_fingerprint = ?2 WHERE session_key = ?1",
                params![key, fingerprint],
            )?;
            return Ok(key);
        }
        // A stale copy may still lack the first turn or cumulative report. Only
        // its *already bound* artifact proves that this exact shorter source
        // history was previously observed as this durable key. A new file
        // replacement/truncation has no such binding.
        let incoming_artifact = source_artifact_key(transaction, identity, incoming, &key)?;
        let lacks_first_turn = !stored.turns.is_empty() && incoming.turns.is_empty();
        if (lacks_first_turn
            || !fingerprint_is_final
            || (format_version >= PRIOR_CODEX_RESPONSE_SNAPSHOT_FORMAT
                && incoming.codex_usage_lineage.is_none()))
            && !stored.tokens_history.is_empty()
            && !incoming.tokens_history.is_empty()
            && incoming.tokens_history.len() <= stored.tokens_history.len()
            && bound_artifact == incoming_artifact
            && provisional_metadata_matches(incoming, &stored)
            && source_histories_match(incoming, &stored, format_version)
        {
            transaction.execute(
                "UPDATE durable_sessions SET last_seen_at_ms = ?2 WHERE session_key = ?1",
                params![key, now],
            )?;
            return Ok(key);
        }
    }

    let mut statement = transaction.prepare(
        "SELECT d.session_key, s.session_json, s.format_version
         FROM durable_sessions d JOIN session_snapshots s
           ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
         WHERE d.identity_key = ?1 AND d.first_event_fingerprint = ?2",
    )?;
    let candidates = statement
        .query_map(params![identity, fingerprint], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);
    for (key, raw, format_version) in candidates {
        let stored: Session = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
        if source_histories_match(incoming, &stored, format_version) {
            transaction.execute(
                "UPDATE durable_sessions SET last_seen_at_ms = ?2 WHERE session_key = ?1",
                params![key, now],
            )?;
            return Ok(key);
        }
    }

    // Older Claude subagent rollouts can lack a provider `agentId`, leaving
    // the parser to use the filename stem as `id`. A rename then changes the
    // normal storage key. Limit this fallback strictly to Claude subagents
    // with the same parent and a non-empty compatible event lineage.
    if is_legacy_claude_subagent(incoming) {
        let parent = incoming.parent_thread_id.as_deref().expect("checked above");
        if !incoming.tokens_history.is_empty() {
            let prefix = format!("claude_code:subagent:{parent}:%");
            let matched_key = {
                let mut statement = transaction.prepare(
                    "SELECT d.session_key, s.session_json
                     FROM durable_sessions d JOIN session_snapshots s
                       ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
                     WHERE d.identity_key LIKE ?1 AND d.session_key <> ?2",
                )?;
                let mut rows = statement.query(params![prefix, identity])?;
                let mut found = None;
                while let Some(row) = rows.next()? {
                    let key: String = row.get(0)?;
                    let raw: Vec<u8> = row.get(1)?;
                    let stored: Session = serde_json::from_slice(&raw)
                        .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
                    if is_legacy_claude_subagent(&stored)
                        && stored.parent_thread_id.as_deref() == Some(parent)
                        && !stored.tokens_history.is_empty()
                        && histories_share_lineage(&incoming.tokens_history, &stored.tokens_history)
                    {
                        found = Some(key);
                        break;
                    }
                }
                found
            };
            if let Some(key) = matched_key {
                transaction.execute(
                    "UPDATE durable_sessions SET last_seen_at_ms = ?2 WHERE session_key = ?1",
                    params![key, now],
                )?;
                return Ok(key);
            }
        }
    }

    // A provisional fingerprint can already have last-only token facts.
    // Finalize the path owner (or the sole moved candidate) only on a proven append.
    if fingerprint_is_final {
        let mut statement = transaction.prepare(
            "SELECT d.session_key, s.session_json, s.format_version,
                    EXISTS(SELECT 1 FROM source_locations l WHERE l.path=?2 AND l.session_key=d.session_key) AS bound
             FROM durable_sessions d JOIN session_snapshots s
               ON s.session_key=d.session_key AND s.version=d.current_snapshot_version
             WHERE d.identity_key=?1 AND d.fingerprint_is_final=0 ORDER BY bound DESC LIMIT 2",
        )?;
        let mut rows = statement.query(params![identity, path])?;
        let provisional = if let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let raw: Vec<u8> = row.get(1)?;
            let format: i64 = row.get(2)?;
            let bound: bool = row.get(3)?;
            if bound || rows.next()?.is_none() {
                let stored: Session = serde_json::from_slice(&raw).with_context(|| {
                    format!("corrupt provisional durable session snapshot for {key}")
                })?;
                let incoming_count = match format {
                    1 => legacy_token_events(incoming).count(),
                    SNAPSHOT_FORMAT_VERSION | PRIOR_CODEX_RESPONSE_SNAPSHOT_FORMAT => {
                        checkpoint_token_events(incoming).len()
                    }
                    _ => incoming.tokens_history.len(),
                };
                (provisional_metadata_matches(incoming, &stored)
                    && stored.tokens_history.len() <= incoming_count
                    && source_histories_match(incoming, &stored, format))
                .then_some(key)
            } else {
                None
            }
        } else {
            None
        };
        drop(rows);
        drop(statement);
        if let Some(key) = provisional {
            transaction.execute(
                "UPDATE durable_sessions SET first_event_fingerprint = ?2, fingerprint_is_final = 1, last_seen_at_ms = ?3 WHERE session_key = ?1",
                params![key, fingerprint, now],
            )?;
            transaction.execute(
                "UPDATE source_artifacts SET first_event_fingerprint = ?2 WHERE session_key = ?1",
                params![key, fingerprint],
            )?;
            return Ok(key);
        }
    }

    // Provider identities are already harness-namespaced and path-independent.
    // Keeping that readable key lets every layer share one stable identifier.
    let base_key = identity.to_owned();
    let existing: Option<String> = transaction
        .query_row(
            "SELECT session_key FROM durable_sessions WHERE session_key = ?1",
            [&base_key],
            |row| row.get(0),
        )
        .optional()?;
    let key = if existing.is_some() {
        format!(
            "{base_key}:collision:{fingerprint}:{}",
            history_lineage(incoming.tokens_history.iter().map(Cow::Borrowed))
        )
    } else {
        base_key
    };
    transaction.execute(
        "INSERT INTO durable_sessions(session_key, identity_key, first_event_fingerprint, fingerprint_is_final, created_at_ms, last_seen_at_ms)
         VALUES(?1, ?2, ?3, ?4, ?5, ?5)",
        params![key, identity, fingerprint, fingerprint_is_final as i64, now],
    )?;
    Ok(key)
}

/// Gemini's recorder appends full revisions of a message. A change in its
/// projected events can therefore be an append of the same source, even
/// though it is not an append of those events.
fn match_gemini_observation(
    transaction: &Transaction<'_>,
    source_path: &Path,
    path_key: &str,
    identity: &str,
    fingerprint: &str,
    incoming: &Session,
) -> Result<Option<(String, SnapshotPolicy)>> {
    let Some(source) = &incoming.gemini_source else {
        return Ok(None);
    };
    let mut statement = transaction.prepare(
        "SELECT d.session_key, s.session_json, d.first_event_fingerprint, l.artifact_key
         FROM durable_sessions d
         JOIN session_snapshots s ON s.session_key=d.session_key AND s.version=d.current_snapshot_version
         LEFT JOIN source_locations l ON l.session_key=d.session_key AND l.path=?2
         WHERE d.identity_key=?1
         ORDER BY l.path IS NOT NULL DESC",
    )?;
    let mut rows = statement.query(params![identity, path_key])?;
    let mut matched = None;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let raw: Vec<u8> = row.get(1)?;
        let current_fingerprint: String = row.get(2)?;
        let bound_artifact: Option<String> = row.get(3)?;
        let current: Session = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt Gemini snapshot for {key}"))?;
        if !provisional_metadata_matches(incoming, &current) {
            continue;
        }
        let compatible = histories_share_lineage(&incoming.tokens_history, &current.tokens_history);
        // Compatible projections with the same fingerprint use ordinary
        // reconciliation, unless the strict source ordering can change which
        // snapshot is kept (for example, an older copy with the same time).
        if compatible
            && fingerprint == current_fingerprint
            && incoming.tokens_history.len() > current.tokens_history.len()
        {
            continue;
        }
        let policy = match &current.gemini_source {
            Some(prior) if source.bytes > prior.bytes => {
                if compatible
                    && fingerprint == current_fingerprint
                    && incoming.tokens_history.len() >= current.tokens_history.len()
                {
                    continue;
                }
                if !crate::gemini_parser::proves_append(source_path, prior, source)? {
                    continue;
                }
                if compatible && incoming.tokens_history.len() >= current.tokens_history.len() {
                    SnapshotPolicy::Source
                } else {
                    SnapshotPolicy::GeminiRevision
                }
            }
            Some(prior) if source.bytes < prior.bytes => {
                let known_artifact = match bound_artifact.as_deref() {
                    Some(artifact) => {
                        source_artifact_key(transaction, identity, incoming, &key)? == artifact
                    }
                    None => false,
                };
                let proven_prefix = || {
                    crate::gemini_parser::proves_append(
                        Path::new(&current.file_path),
                        source,
                        prior,
                    )
                    .unwrap_or(false)
                };
                if !known_artifact && !proven_prefix() {
                    continue;
                }
                SnapshotPolicy::GeminiStale
            }
            None if bound_artifact.is_some() && incoming.last_event_at >= current.last_event_at => {
                if compatible
                    && incoming.tokens_history.len() >= current.tokens_history.len()
                    && fingerprint == current_fingerprint
                {
                    continue;
                }
                let Some(legacy) =
                    crate::gemini_parser::verified_legacy_history(source_path, source)?
                else {
                    continue;
                };
                if legacy.len() < current.tokens_history.len()
                    || !histories_share_lineage(&legacy, &current.tokens_history)
                {
                    continue;
                }
                SnapshotPolicy::GeminiRevision
            }
            _ => continue,
        };
        if bound_artifact.is_some() {
            return Ok(Some((key, policy)));
        }
        if matched.is_some() {
            // A shared prefix cannot distinguish two diverging copies.
            return Ok(None);
        }
        matched = Some((key, policy));
    }
    Ok(matched)
}

#[derive(Clone, Copy)]
enum SnapshotPolicy {
    /// Transcript observations must never replace a more complete/newer
    /// materialized snapshot from a different copy of the same lineage.
    Source,
    /// A verified Gemini source append can revise existing token events.
    GeminiRevision,
    /// An older observation of this Gemini source updates availability only.
    GeminiStale,
    /// Local overlays intentionally change display metadata without a source
    /// scan and must remain writable even when their token history is older.
    MetadataOverlay,
}

/// Resolves the rebuild's cache key from the on-disk path. The history store
/// folds case on Windows, while WalkDir preserves the configured root's
/// spelling. Scans can fall back to the canonical key after the sweep removes
/// any stale entry under the configured spelling.
fn resolve_scan_cache_key_and_stamp(path: &Path) -> Option<(String, u64, u64)> {
    let canonical = scan_cache::canonical_source_path(path)?;
    let (size, mtime_ms) = scan_cache::file_stamp(&canonical)?;
    Some((canonical.to_string_lossy().into_owned(), size, mtime_ms))
}

/// Writes `session` — the collapsed snapshot this rebuild pass just
/// produced from `path` — into the scan cache under the best key this pass
/// can resolve for it (issue #174), and records the outcome in `touched`
/// for [`sweep_normalized_scan_cache_duplicates`] to reconcile afterward.
///
/// `touched` maps `path`'s [`source_path_key`]-normalized form (case-folded
/// on Windows, `/`-separated — the same normalization every path already
/// went through once on its way out of this store) to `Some(key)` when a
/// fresh write actually landed under `key`, or `None` when it could not
/// (the key/stat could not be resolved right now). Nothing is deleted here
/// directly: the sweep is what removes whatever this write did not reach.
fn record_scan_cache_refresh(
    cache: &ScanCache,
    path: &Path,
    session: &Session,
    observed_before: Option<&str>,
    touched: &mut HashMap<String, Option<String>>,
) {
    let normalized = source_path_key(path);
    match (resolve_scan_cache_key_and_stamp(path), observed_before) {
        (Some((key, size, mtime_ms)), Some(before))
            if crate::transcript::source_generation(path).as_deref() == Some(before) =>
        {
            cache.store_observed(
                &key,
                size,
                mtime_ms,
                session,
                Some(crate::transcript::generation_identity(before)),
            );
            touched.insert(normalized, Some(key));
        }
        _ => {
            touched.insert(normalized, None);
        }
    }
}

/// Records that `path`'s re-parse was declined or failed this rebuild pass
/// (issue #174): nothing here is valid to write, so [`touched`] gets `None`
/// for its normalized form, meaning [`sweep_normalized_scan_cache_duplicates`]
/// will delete every scan-cache row for this logical path regardless of
/// casing — there is nothing this pass produced that a later scan could
/// safely reuse. The history store's own stored snapshot is untouched by
/// this, exactly as documented on [`HistoryStore::rebuild_from_transcripts`]
/// itself; this only concerns the scan cache.
fn record_scan_cache_invalidation(path: &Path, touched: &mut HashMap<String, Option<String>>) {
    touched.insert(source_path_key(path), None);
}

/// After a rebuild pass writes or declines to write each session's
/// scan-cache entry under its own best-resolved key, sweeps the *entire*
/// cache once for any row naming the same logical path under different
/// casing — the gap [`resolve_scan_cache_key_and_stamp`]'s own doc comment
/// flags: `scanner::scan_all` keys new writes off `WalkDir`'s raw path,
/// which carries the *configured provider root's* casing for the root
/// portion, not necessarily the disk's, so a root typed differently than
/// the disk stores it produces a stale row this pass's own canonical-keyed
/// write never touches. Left alone, that row is exactly the staleness this
/// rebuild exists to remove: untouched, it sits ready to be served as a
/// stale hit by the next scan and issue #174 reproduces in full — with this
/// fix present and its own test green, and nothing to show it.
///
/// `touched` (built by [`record_scan_cache_refresh`]/
/// [`record_scan_cache_invalidation`]) maps each rebuilt session's
/// normalized path to the one key that now correctly represents it —
/// `Some(key)` when this pass wrote fresh content there, `None` when it
/// could not (declined/failed re-parse, or an unresolvable key/stat). A
/// cache row survives this sweep only when its own literal key equals that
/// `Some` value; every other row sharing the normalized path is deleted —
/// including, for a `None` entry, one that happens to already carry
/// "correct" casing, since this pass produced nothing valid to keep for
/// that session. A deleted row costs its one session a cold re-parse on the
/// next scan, not the silent, full-corpus staleness a surviving duplicate
/// would.
///
/// One `SELECT path FROM sessions` plus an in-memory pass — not a query per
/// session: `scan_cache.rs`'s `sessions.path` has no expression index a
/// normalized lookup could use, and probing it per session would make this
/// pass cost O(cache size × sessions rebuilt) instead of the O(cache size)
/// this pays once, at the end of the whole rebuild.
fn sweep_normalized_scan_cache_duplicates(
    cache: &ScanCache,
    touched: &HashMap<String, Option<String>>,
) {
    if touched.is_empty() {
        return;
    }
    for key in cache.keys() {
        let normalized = source_path_key(Path::new(&key));
        let Some(expected) = touched.get(&normalized) else {
            continue;
        };
        if expected.as_deref() != Some(key.as_str()) {
            cache.invalidate(&key);
        }
    }
}

/// Durably writes one accumulated re-parse batch for
/// [`HistoryStore::rebuild_from_transcripts`] and clears it, via
/// [`HistoryStore::observe_bulk_batch`] — one shared transaction per batch,
/// per [`SCAN_WRITE_BATCH_SIZE`]'s own rationale. On the batch transaction's
/// own failure (as opposed to any individual session's content, already
/// validated by a successful parse before it was queued here), falls back to
/// [`HistoryStore::observe_bulk`] one session at a time, exactly the retry
/// [`HistoryStore::observe_bulk_batch`]'s doc comment prescribes and
/// `store::AppState::reconcile_scanned_batch_if_current` already performs
/// for a normal scan's batches — so one session this pass cannot persist
/// does not cost the whole batch.
fn flush_rebuild_batch(
    store: &HistoryStore,
    batch: &mut Vec<(PathBuf, Session)>,
    generation: i64,
    reparsed: &mut usize,
    failed: &mut usize,
    on_session_rewritten: &mut dyn FnMut(BulkObserveOutcome),
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let refs: Vec<(&Path, &Session, i64)> = batch
        .iter()
        .map(|(path, session)| (path.as_path(), session, generation))
        .collect();
    match store.observe_bulk_batch(&refs) {
        Ok(outcomes) => {
            *reparsed += outcomes.len();
            for outcome in outcomes {
                on_session_rewritten(outcome);
            }
        }
        Err(error) => {
            tracing::warn!(
                "rebuild: could not persist a batch of {} session(s) as one transaction, \
                 retrying one at a time: {}",
                batch.len(),
                error
            );
            for (path, session) in batch.iter() {
                match store.observe_bulk(path, session, generation) {
                    Ok(outcome) => {
                        *reparsed += 1;
                        on_session_rewritten(outcome);
                    }
                    Err(error) => {
                        *failed += 1;
                        tracing::warn!("rebuild: could not persist {}: {}", path.display(), error);
                    }
                }
            }
        }
    }
    batch.clear();
    Ok(())
}

/// Core per-session write, extracted so both [`HistoryStore::observe_internal`]
/// (one session, its own transaction) and [`HistoryStore::observe_bulk_batch`]
/// (many sessions, one shared transaction) run identical logic — the only
/// difference between a session written singly and one written as part of a
/// batch is where the surrounding `BEGIN`/`COMMIT` falls. Returns
/// `(key, displaced_key, rollups_deferred)`; `displaced_key` is already
/// filtered to exclude the case where the previous occupant of this source
/// path *is* this same durable session (an unchanged/appended observation,
/// not a displacement).
fn observe_one_in_transaction(
    transaction: &Transaction<'_>,
    source_path: &Path,
    session: &Session,
    generation: i64,
    maintain_rollups: bool,
) -> Result<(String, Option<String>, bool)> {
    let path = source_path_key(source_path);
    let identity = provider_identity(session)?;
    let fingerprint = first_event_fingerprint(session);
    let fingerprint_is_final = match &session.gemini_source {
        Some(source) => source.first_legacy_event.is_some() || !session.tokens_history.is_empty(),
        None => legacy_token_events(session).next().is_some(),
    };
    let now = now_ms();
    if lifecycle::is_excluded(transaction, session)? {
        return Err(PurgedSource.into());
    }

    let displaced_key: Option<String> = transaction
        .query_row(
            "SELECT session_key FROM source_locations WHERE path = ?1",
            [path.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    let (key, snapshot_policy) = match match_gemini_observation(
        transaction,
        source_path,
        &path,
        &identity,
        &fingerprint,
        session,
    )? {
        Some((key, policy)) => {
            if matches!(policy, SnapshotPolicy::GeminiStale) {
                transaction.execute(
                    "UPDATE durable_sessions SET last_seen_at_ms=?2 WHERE session_key=?1",
                    params![key, now],
                )?;
            } else {
                transaction.execute(
                    "UPDATE durable_sessions SET last_seen_at_ms=?2, first_event_fingerprint=?3,
                        fingerprint_is_final=?4 WHERE session_key=?1",
                    params![key, now, fingerprint, fingerprint_is_final as i64],
                )?;
                transaction.execute(
                    "UPDATE source_artifacts SET first_event_fingerprint=?2 WHERE session_key=?1",
                    params![key, fingerprint],
                )?;
            }
            (key, policy)
        }
        None => (
            reconcile_session(
                transaction,
                &path,
                &identity,
                &fingerprint,
                fingerprint_is_final,
                session,
                now,
            )?,
            SnapshotPolicy::Source,
        ),
    };
    let mut archived_session = session.clone();
    archived_session.storage_id = key.clone();
    archived_session.source_availability = SourceAvailability::Present;
    archived_session.lifecycle = SessionLifecycle::Present;
    archived_session.file_path = path.clone();
    apply_project_identity(transaction, &key, &mut archived_session)?;
    let artifact_key = source_artifact_key(transaction, &identity, session, &key)?;
    let artifact_rows = transaction.execute(
        "INSERT INTO source_artifacts(artifact_key, identity_key, first_event_fingerprint, session_key, created_at_ms, last_seen_at_ms)
         SELECT ?1, identity_key, first_event_fingerprint, session_key, ?3, ?3
         FROM durable_sessions WHERE session_key = ?2
         ON CONFLICT(artifact_key) DO UPDATE SET last_seen_at_ms = excluded.last_seen_at_ms,
             first_event_fingerprint = excluded.first_event_fingerprint
         WHERE source_artifacts.session_key = excluded.session_key",
        params![artifact_key, key, now],
    )?;
    if artifact_rows != 1 {
        bail!("source artifact belongs to a different durable session");
    }
    transaction.execute(
        "INSERT INTO source_locations(path, artifact_key, session_key, present, first_seen_at_ms, last_seen_at_ms, seen_generation)
         VALUES(?1, ?2, ?3, 1, ?4, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET artifact_key = excluded.artifact_key,
             session_key = excluded.session_key, present = 1,
             last_seen_at_ms = excluded.last_seen_at_ms,
             seen_generation = MAX(source_locations.seen_generation, excluded.seen_generation)",
        params![path, artifact_key, key, now, generation],
    )?;
    transaction.execute(
        "UPDATE durable_sessions SET lifecycle='present' WHERE session_key=?1",
        [key.as_str()],
    )?;
    if let Some(previous) = displaced_key.as_ref().filter(|previous| *previous != &key) {
        transaction.execute("UPDATE durable_sessions SET lifecycle='superseded' WHERE session_key=?1 AND NOT EXISTS(SELECT 1 FROM source_locations WHERE session_key=?1 AND present=1)",[previous])?;
    }
    // Most scans see an unchanged, fully parsed snapshot. Its stable hash
    // makes it safe to skip walking/re-inserting the complete history;
    // appends and resumes necessarily change the snapshot and still take
    // the idempotent normalized-event path below.
    let (facts_changed, cache_durations_changed) = store_snapshot(
        transaction,
        &key,
        &mut archived_session,
        now,
        snapshot_policy,
    )?;
    if facts_changed {
        store_token_events(
            transaction,
            &key,
            &archived_session.tokens_history,
            session.harness == codex_provider_id(),
            cache_durations_changed,
            maintain_rollups,
        )?;
        store_tool_events(
            transaction,
            &key,
            &session.tool_observations,
            maintain_rollups,
        )?;
        store_finding_events(transaction, &key, &session.optimization_findings)?;
        // Only clear `ledger_dirty` once the normalized fact tables have been
        // synchronized against the snapshot.
        transaction.execute(
            "UPDATE durable_sessions SET ledger_dirty = 0 WHERE session_key = ?1",
            [key.as_str()],
        )?;
    }
    let rollups_deferred = !maintain_rollups && facts_changed;
    if rollups_deferred {
        mark_rollups_stale(transaction, &key)?;
    }
    refresh_collision_flags(transaction, &identity)?;
    let displaced_key = displaced_key.filter(|previous| previous != &key);
    Ok((key, displaced_key, rollups_deferred))
}

/// Core per-session write shared by [`HistoryStore::update_snapshot`] (one
/// session, its own transaction) and [`HistoryStore::update_snapshot_batch`]
/// (many sessions, one shared transaction) — mirrors how
/// [`observe_one_in_transaction`] is shared between `observe`/`observe_bulk`
/// and `observe_bulk_batch`. Returns the durable storage key so the caller
/// can reload it with `load_one` once the surrounding transaction has
/// committed.
fn update_snapshot_in_transaction(
    transaction: &Transaction<'_>,
    session: &Session,
) -> Result<String> {
    let key = session.effective_storage_id();
    let mut archived = session.clone();
    archived.storage_id = key.clone();
    let now = now_ms();
    let exists: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM durable_sessions WHERE session_key = ?1",
            [key.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        bail!("cannot update snapshot for unknown durable session {key}");
    }
    apply_project_identity(transaction, &key, &mut archived)?;
    // A metadata overlay may legitimately carry history that differs from
    // the durable snapshot (its caller's in-memory copy can be ahead when
    // an observe failed, or behind by design). Fact tables are only ever
    // written by the observe path's monotonic flow — an overlay that
    // advances the snapshot past the facts marks the session dirty so
    // aggregation computes it from memory, durably, until the next
    // successful observe realigns everything and clears the flag.
    let history_matches_durable = {
        let current: Option<Vec<u8>> = transaction
            .query_row(
                "SELECT s.session_json FROM durable_sessions d
                 JOIN session_snapshots s
                   ON s.session_key = d.session_key
                  AND s.version = d.current_snapshot_version
                 WHERE d.session_key = ?1",
                [key.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        match current.and_then(|raw| serde_json::from_slice::<Session>(&raw).ok()) {
            Some(durable) => {
                durable.tokens_history.len() == archived.tokens_history.len()
                    && durable.tokens_history.last().map(|point| point.timestamp)
                        == archived.tokens_history.last().map(|point| point.timestamp)
                    && durable.tool_observations.len() == archived.tool_observations.len()
                    && durable.optimization_findings.len() == archived.optimization_findings.len()
            }
            None => false,
        }
    };
    store_snapshot(
        transaction,
        &key,
        &mut archived,
        now,
        SnapshotPolicy::MetadataOverlay,
    )?;
    transaction.execute(
        "UPDATE durable_sessions SET last_seen_at_ms = ?2, ledger_dirty = MAX(ledger_dirty, ?3) WHERE session_key = ?1",
        params![key, now, !history_matches_durable],
    )?;
    Ok(key)
}

/// Core per-session write for [`HistoryStore::overlay_thread_names`]. Reads
/// the current durable snapshot exactly once, patches only `thread_name` on
/// that copy, and writes it straight back — see `overlay_thread_names`'s doc
/// comment for why this can skip both the second reload
/// [`update_snapshot_in_transaction`] does for its divergence check and the
/// `ledger_dirty` marking that check would otherwise produce: the content
/// this writes back came from the ledger itself, moments earlier, in the
/// same transaction, so it cannot have diverged from the ledger's own fact
/// tables.
/// `history_meta` key marking whether `rollup_*` is behind the fact tables
/// (issue #132). `history_meta` is a pre-existing generic key/value table —
/// adding this key is not a schema change, so it does not move
/// `SCHEMA_VERSION` or the committed schema fingerprint.
const ROLLUPS_STALE_META_KEY: &str = "rollups_stale";

/// Applies a durable thread-name overlay to a session decoded from its
/// snapshot blob (issue #141).
///
/// `thread_name` is the one field that can live in two places: inside
/// `session_json`, where the parser puts it, and in
/// `durable_sessions.thread_name_overlay`, where the session-index overlay
/// pass writes it without rewriting a whole snapshot. When the overlay is
/// set it wins, including when it is set to `None` — the session index can
/// legitimately remove a name, and honouring only non-null overlays would
/// silently resurrect a deleted one.
///
/// Every path that decodes a `Session` for the application to see must call
/// this, or an overlaid name silently reverts to whatever the snapshot last
/// happened to contain.
fn apply_thread_name_overlay(session: &mut Session, overlay_set: bool, overlay: Option<String>) {
    if overlay_set {
        session.thread_name = overlay;
    }
}

fn overlay_thread_name_in_transaction(
    transaction: &Transaction<'_>,
    key: &str,
    thread_name: Option<&str>,
) -> Result<()> {
    // Issue #141: a targeted two-column update, not a read-modify-write of
    // the snapshot blob.
    //
    // This used to `SELECT` the full `session_json`, deserialize it into a
    // `Session`, patch one field, re-serialize, and `INSERT` an entirely new
    // snapshot row. For an overlay pass over ~400 changed sessions at field
    // scale that is ~120 MB read and ~120 MB written to change 400 short
    // strings — plus the transient deserialization churn, which showed up as
    // ~100 MB of permanent RSS the app then held for hours (#182).
    //
    // Now `thread_name` has somewhere to live outside the blob, so this is
    // one small `UPDATE` per changed session and no session content is read
    // or written at all.
    let updated = transaction.execute(
        "UPDATE durable_sessions
            SET thread_name_overlay = ?2, thread_name_overlay_set = 1
          WHERE session_key = ?1
            AND (thread_name_overlay_set = 0 OR thread_name_overlay IS NOT ?2)",
        params![key, thread_name],
    )?;
    if updated == 0 {
        // Either the session does not exist, or the overlay already says
        // exactly this. Only the first is an error, and the two are told
        // apart cheaply — no snapshot blob is touched either way. The
        // already-current case is a genuine no-op, as before: it must not
        // bump anything for a session the caller merely re-confirmed.
        let exists: bool = transaction
            .query_row(
                "SELECT 1 FROM durable_sessions WHERE session_key = ?1",
                [key],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            bail!("cannot update snapshot for unknown durable session {key}");
        }
    }
    Ok(())
}

/// Prefix under which one `history_meta` row per session records that this
/// session's rollup maintenance was deferred and not yet made good (issue
/// #154). `history_meta` is the pre-existing generic key/value table, so
/// this needs no schema change, exactly as `ROLLUPS_STALE_META_KEY` itself
/// does not.
const ROLLUPS_PENDING_PREFIX: &str = "rollups_pending:";

/// The deferred session keys, as a subquery rather than a Rust-side list.
///
/// Keeping the set in SQL is what makes the scoped rebuild below a handful
/// of plain statements: no key list crosses into Rust, so there is no
/// chunking around SQLite's bound-variable limit and no second source of
/// truth that could disagree with what is actually recorded. `17` is one
/// past `ROLLUPS_PENDING_PREFIX`'s 16 characters.
const PENDING_ROLLUP_SESSIONS_SQL: &str =
    "SELECT substr(key, 17) FROM history_meta WHERE key LIKE 'rollups_pending:%'";

fn mark_rollups_stale(transaction: &Transaction<'_>, session_key: &str) -> Result<()> {
    transaction.execute(
        "INSERT INTO history_meta(key, value) VALUES(?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = '1'",
        [ROLLUPS_STALE_META_KEY],
    )?;
    // Also record *which* session deferred, so the rebuild can be
    // proportional to what actually changed instead of recomputing the whole
    // ledger. The boolean above is kept alongside it, unchanged, so a
    // database written by an older build — which set the boolean and nothing
    // else — is still recognised as needing a rebuild (see
    // `rebuild_rollups_if_stale`).
    transaction.execute(
        "INSERT INTO history_meta(key, value) VALUES(?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = '1'",
        [format!("{ROLLUPS_PENDING_PREFIX}{session_key}")],
    )?;
    Ok(())
}

fn clear_rollups_stale(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute(
        "INSERT INTO history_meta(key, value) VALUES(?1, '0')
         ON CONFLICT(key) DO UPDATE SET value = '0'",
        [ROLLUPS_STALE_META_KEY],
    )?;
    transaction.execute(
        "DELETE FROM history_meta WHERE key LIKE 'rollups_pending:%'",
        [],
    )?;
    Ok(())
}

/// How many sessions are recorded as having deferred rollup maintenance.
fn pending_rollup_session_count(connection: &Connection) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM history_meta WHERE key LIKE 'rollups_pending:%'",
        [],
        |row| row.get(0),
    )?)
}

fn rollups_are_stale(connection: &Connection) -> Result<bool> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM history_meta WHERE key = ?1",
            [ROLLUPS_STALE_META_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() == Some("1"))
}

/// Full, deterministic rebuild of every `rollup_*` table from the fact
/// tables it derives from — the same SQL `GROUP BY` shape `migrate()` uses
/// to backfill rollups (`v3_to_v4_rollup_backfill`), extended with the
/// `cache_creation_input_tokens` column the v4->v5 step adds and the
/// `origin`-derived columns the v6->v7 step adds, since both columns exist
/// unconditionally on any store new enough to reach this code path. `SUM`
/// over the complete fact set is exactly equivalent to the additive
/// per-event upserts `store_token_events`/`store_tool_events` perform when
/// `maintain_rollups` is true — same operation, applied once instead of
/// incrementally — so this reproduces bit-identical rollup rows regardless
/// of how many `observe_bulk` calls deferred rollup maintenance since the
/// last rebuild. Never touches a session snapshot or re-parses a transcript.
/// What a scan-completion rollup rebuild actually did, so the caller's
/// metric can say which rather than only whether (issue #154). Before this,
/// `rebuilt: true` was recorded on every launch and could not distinguish a
/// proportional rebuild from a full-ledger one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollupRebuildOutcome {
    /// Nothing had deferred; no rebuild ran.
    NothingDeferred,
    /// Rebuilt exactly the sessions recorded as having deferred.
    Scoped { sessions: i64 },
    /// Rebuilt everything, because the deferred set was not recorded — a
    /// database written by a build older than this change.
    EntireLedger,
}

/// Which sessions a rollup rebuild covers (issue #154).
///
/// `observe_bulk` defers rollup maintenance and a bulk scan runs on every
/// startup, so the "did anything defer?" question was always answered yes at
/// whole-store granularity — turning a scan of ~100 changed files into a
/// full O(entire ledger) recompute, 22.5 s at the worst recorded field
/// measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollupScope {
    /// Every session. The crash-recovery path this rebuild was designed as,
    /// and the fallback whenever the deferred set is not known precisely —
    /// notably a database written by a build that recorded only the boolean
    /// marker.
    EntireLedger,
    /// Only the sessions recorded as having deferred, via
    /// `PENDING_ROLLUP_SESSIONS_SQL`.
    DeferredSessions,
}

fn token_rollup_insert(filter: &str, include_cache_durations: bool) -> String {
    let (duration_columns, duration_sums) = if include_cache_durations {
        (
            ", cache_creation_5m_input_tokens, cache_creation_1h_input_tokens",
            ", SUM(cache_creation_5m_input_tokens), SUM(cache_creation_1h_input_tokens)",
        )
    } else {
        // The v17 repair runs before the duration columns are installed.
        ("", "")
    };
    format!("INSERT INTO rollup_token_totals(
           session_key, hour_bucket, model, service_tier,
           input_tokens, cached_input_tokens, output_tokens, reasoning_output_tokens, total_tokens,
           cache_creation_input_tokens{duration_columns})
         SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(service_tier, ''),
           SUM(input_tokens), SUM(cached_input_tokens), SUM(output_tokens),
           SUM(reasoning_output_tokens), SUM(total_tokens), SUM(cache_creation_input_tokens){duration_sums}
         FROM durable_token_events {filter}
         GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(service_tier, '');")
}

fn rebuild_rollups_in_transaction(transaction: &Transaction<'_>, scope: RollupScope) -> Result<()> {
    // The scope is spliced in as SQL text, not bound as parameters: it is one
    // of two compile-time constants, and expressing the deferred set as a
    // subquery is what keeps this a handful of plain statements. No caller
    // value reaches this string.
    let (filter, mutation_filter) = match scope {
        RollupScope::EntireLedger => (String::new(), String::new()),
        RollupScope::DeferredSessions => (
            format!("WHERE session_key IN ({PENDING_ROLLUP_SESSIONS_SQL})"),
            format!("AND session_key IN ({PENDING_ROLLUP_SESSIONS_SQL})"),
        ),
    };
    let token_rollup = token_rollup_insert(&filter, true);
    transaction.execute_batch(&format!(
        "DELETE FROM rollup_token_totals {filter};
             DELETE FROM rollup_tool_metrics {filter};
             DELETE FROM rollup_mutation_chains {filter};
             DELETE FROM rollup_tool_dimensions {filter};"
    ))?;
    transaction.execute_batch(&format!(
        "{token_rollup}

         INSERT INTO rollup_tool_metrics(
           session_key, hour_bucket, model, calls, reads, searches, mutations, commands, other,
           successes, failures, unknown, duration_ms, output_bytes,
           core_origin_calls, mcp_origin_calls, provider_origin_calls, unknown_origin_calls)
         SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''),
           COUNT(*),
           SUM(CASE WHEN kind = 'read' THEN 1 ELSE 0 END),
           SUM(CASE WHEN kind = 'search' THEN 1 ELSE 0 END),
           SUM(CASE WHEN kind = 'mutation' THEN 1 ELSE 0 END),
           SUM(CASE WHEN kind = 'command' THEN 1 ELSE 0 END),
           SUM(CASE WHEN kind = 'other' THEN 1 ELSE 0 END),
           SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END),
           SUM(CASE WHEN outcome = 'failure' THEN 1 ELSE 0 END),
           SUM(CASE WHEN outcome NOT IN ('success', 'failure') THEN 1 ELSE 0 END),
           SUM(COALESCE(duration_ms, 0)),
           SUM(output_bytes),
           SUM(CASE WHEN origin = 'core' THEN 1 ELSE 0 END),
           SUM(CASE WHEN origin = 'mcp' THEN 1 ELSE 0 END),
           SUM(CASE WHEN origin = 'provider' THEN 1 ELSE 0 END),
           SUM(CASE WHEN origin NOT IN ('core', 'mcp', 'provider') THEN 1 ELSE 0 END)
         FROM durable_tool_events {filter}
         GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, '');

         INSERT INTO rollup_mutation_chains(session_key, hour_bucket, model, turn_id, target, mutation_count)
         SELECT session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(turn_id, ''), COALESCE(target, ''), COUNT(*)
         FROM durable_tool_events
         WHERE kind = 'mutation' {mutation_filter}
         GROUP BY session_key, timestamp_ms / 3600000, COALESCE(model, ''), COALESCE(turn_id, ''), COALESCE(target, '');

         INSERT INTO rollup_tool_dimensions(
           session_key, hour_bucket, dimension_kind, dimension_value, calls, failures, output_bytes, duration_ms)
         SELECT session_key, timestamp_ms / 3600000, dimension_kind, dimension_value,
           COUNT(*),
           SUM(CASE WHEN outcome = 'failure' THEN 1 ELSE 0 END),
           SUM(output_bytes),
           SUM(COALESCE(duration_ms, 0))
         FROM durable_tool_dimension_events {filter}
         GROUP BY session_key, timestamp_ms / 3600000, dimension_kind, dimension_value;"
    ))?;
    Ok(())
}

fn replace_gemini_token_events(
    transaction: &Transaction<'_>,
    key: &str,
    current: &Session,
) -> Result<()> {
    let keys = current.tokens_history.iter().map(token_event_key);
    let mut statement = transaction.prepare(
        "SELECT event_index, event_key FROM durable_token_events WHERE session_key=?1 ORDER BY event_index",
    )?;
    let mut rows = statement.query([key])?;
    for (index, expected) in keys.enumerate() {
        let row = rows
            .next()?
            .context("Gemini snapshot has an unretained token event")?;
        if row.get::<_, i64>(0)? != i64::try_from(index)? || row.get::<_, String>(1)? != expected {
            bail!("Gemini snapshot does not cover retained token facts for {key}");
        }
    }
    if rows.next()?.is_some() {
        bail!("Gemini snapshot does not cover retained token facts for {key}");
    }
    transaction.execute(
        "DELETE FROM durable_token_events WHERE session_key=?1",
        [key],
    )?;
    transaction.execute(
        "DELETE FROM rollup_token_totals WHERE session_key=?1",
        [key],
    )?;
    Ok(())
}

fn store_snapshot(
    transaction: &Transaction<'_>,
    key: &str,
    incoming: &mut Session,
    now: i64,
    policy: SnapshotPolicy,
) -> Result<(bool, bool)> {
    if matches!(policy, SnapshotPolicy::GeminiStale) {
        return Ok((false, false));
    }
    let mut raw = serde_json::to_vec(&*incoming).context("could not encode session snapshot")?;
    let mut snapshot_hash = stable_hash_bytes(&raw);
    let current = transaction
        .query_row(
            "SELECT d.current_snapshot_version, d.current_snapshot_hash, s.session_json, s.format_version, d.ledger_dirty
             FROM durable_sessions d LEFT JOIN session_snapshots s
               ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             WHERE d.session_key = ?1",
            [key],
            |row| Ok((row.get::<_,i64>(0)?, row.get::<_,Option<String>>(1)?, row.get::<_,Option<Vec<u8>>>(2)?, row.get::<_,Option<i64>>(3)?, row.get::<_,bool>(4)?)),
        )
        .optional()?;
    let Some((version, current_hash, current_raw, prior_format, dirty)) = current else {
        bail!("missing durable session {key} while storing snapshot");
    };
    if current_hash.as_deref() == Some(snapshot_hash.as_str()) {
        return Ok((dirty && matches!(policy, SnapshotPolicy::Source), false));
    }
    let mut cache_durations_changed = false;
    if matches!(
        policy,
        SnapshotPolicy::Source | SnapshotPolicy::GeminiRevision
    ) {
        if let Some(current_raw) = current_raw {
            let current: Session = serde_json::from_slice(&current_raw)
                .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
            let format = prior_format.unwrap_or(SNAPSHOT_FORMAT_VERSION);
            if matches!(policy, SnapshotPolicy::GeminiRevision) {
                replace_gemini_token_events(transaction, key, &current)?;
            } else if incoming.codex_usage_lineage.is_some()
                && format < CODEX_RESPONSE_SNAPSHOT_FORMAT
            {
                if !checkpoint_upgrade_covers_snapshot(incoming, &current, format) {
                    return Ok((false, false));
                }
                if format == 1 {
                    verify_replaced_token_facts(transaction, key, legacy_token_events(incoming))?;
                } else if format == PRIOR_CODEX_RESPONSE_SNAPSHOT_FORMAT {
                    verify_replaced_token_facts(
                        transaction,
                        key,
                        current.tokens_history.iter().map(Cow::Borrowed),
                    )?;
                } else {
                    verify_replaced_token_facts(
                        transaction,
                        key,
                        checkpoint_token_events(incoming).iter().map(Cow::Borrowed),
                    )?;
                }
                clear_token_events(transaction, key)?;
            } else if format >= PRIOR_CODEX_RESPONSE_SNAPSHOT_FORMAT
                && incoming.codex_usage_lineage.is_none()
            {
                // A stale source copy cannot write checkpoint-only facts over
                // response-attributed ones after the archive upgrades.
                return Ok((false, false));
            } else if format == 1 && !incoming.legacy_token_deltas.is_empty() {
                // A shorter copy can have more events after a reparse adds last-only calls.
                let legacy_keys: Vec<_> = legacy_token_events(incoming)
                    .map(|point| token_event_key(&point))
                    .collect();
                if legacy_keys.len() < current.tokens_history.len()
                    || incoming.last_event_at < current.last_event_at
                    || (incoming.turns.is_empty() && !current.turns.is_empty())
                {
                    return Ok((false, false));
                }
                if !source_histories_match(incoming, &current, 1) {
                    bail!("legacy token lineage changed while updating {key}");
                }
                verify_replaced_token_facts(transaction, key, legacy_token_events(incoming))?;
                clear_token_events(transaction, key)?;
            } else if !source_snapshot_is_monotonic(incoming, &current) {
                return Ok((false, false));
            } else if incoming.harness == claude_code_provider_id() {
                let (restored_evidence, new_evidence) =
                    merge_claude_cache_write_evidence(incoming, &current)?;
                cache_durations_changed = new_evidence;
                if restored_evidence {
                    raw = serde_json::to_vec(&*incoming)
                        .context("could not encode session snapshot")?;
                    snapshot_hash = stable_hash_bytes(&raw);
                    if current_hash.as_deref() == Some(snapshot_hash.as_str()) {
                        return Ok((dirty, false));
                    }
                }
            }
        }
    }
    let next_version = version + 1;
    let format_version = match policy {
        SnapshotPolicy::MetadataOverlay => prior_format.unwrap_or(SNAPSHOT_FORMAT_VERSION),
        SnapshotPolicy::Source if incoming.codex_usage_lineage.is_some() => {
            CODEX_RESPONSE_SNAPSHOT_FORMAT
        }

        SnapshotPolicy::Source | SnapshotPolicy::GeminiRevision => SNAPSHOT_FORMAT_VERSION,
        SnapshotPolicy::GeminiStale => {
            unreachable!("stale sources return before writing a snapshot")
        }
    };
    transaction.execute(
        "INSERT INTO session_snapshots(session_key, version, format_version, snapshot_hash, captured_at_ms, session_json)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![key, next_version, format_version, snapshot_hash, now, raw],
    )?;
    // Clearing the thread-name overlay is part of storing a snapshot (issue
    // #141). The overlay exists so the session-index pass can change one
    // short string without rewriting session content; once a full snapshot
    // *is* written, its own `thread_name` is current and authoritative
    // again, and leaving a stale overlay set would shadow it.
    //
    // This deliberately keeps the observable behaviour identical to before
    // the overlay column existed. In particular a rebuild, which re-parses
    // from the source transcript, drops an overlaid name exactly as it
    // always did — the overlay is a storage optimization here, not a change
    // to which value wins.
    //
    // Only reached when a snapshot is actually written: the unchanged-hash
    // and non-monotonic early returns above leave the overlay alone, since
    // they leave `session_json` alone too.
    transaction.execute(
        "UPDATE durable_sessions
            SET current_snapshot_version = ?2,
                current_snapshot_hash = ?3,
                thread_name_overlay = NULL,
                thread_name_overlay_set = 0
          WHERE session_key = ?1",
        params![key, next_version, snapshot_hash],
    )?;
    transaction.execute(
        "DELETE FROM session_snapshots WHERE session_key = ?1 AND version <> ?2",
        params![key, next_version],
    )?;
    lifecycle::store_summary(transaction, key, incoming)?;
    Ok((true, cache_durations_changed))
}

fn verify_replaced_token_facts<'a>(
    transaction: &Transaction<'_>,
    key: &str,
    projected: impl Iterator<Item = Cow<'a, TokenHistoryPoint>>,
) -> Result<()> {
    // A legacy display snapshot can be shorter than the facts it describes.
    // Replacing the projection is safe only if every indexed fact is proved.
    let keys: Vec<_> = projected.map(|point| token_event_key(&point)).collect();
    let mut facts = transaction.prepare(
        "SELECT event_index, event_key FROM durable_token_events WHERE session_key = ?1",
    )?;
    let mut rows = facts.query([key])?;
    while let Some(row) = rows.next()? {
        let index = usize::try_from(row.get::<_, i64>(0)?)?;
        let event_key: String = row.get(1)?;
        if keys.get(index) != Some(&event_key) {
            bail!("source does not cover retained token facts for {key}");
        }
    }
    Ok(())
}

fn clear_token_events(transaction: &Transaction<'_>, key: &str) -> Result<()> {
    transaction.execute(
        "DELETE FROM durable_token_events WHERE session_key = ?1",
        [key],
    )?;
    transaction.execute(
        "DELETE FROM rollup_token_totals WHERE session_key = ?1",
        [key],
    )?;
    Ok(())
}

/// Preserve already-recorded classifications when a matching token event is
/// replayed without its full duration evidence. A replay can classify more
/// writes, but a conflicting split cannot erase established classifications.
fn merge_claude_cache_write_evidence(
    incoming: &mut Session,
    stored: &Session,
) -> Result<(bool, bool)> {
    let durations = |tokens: &TokenTotals| {
        (
            tokens.cache_creation_5m_input_tokens,
            tokens.cache_creation_1h_input_tokens,
        )
    };
    // Claude attributes every request after the first human prompt to a turn.
    // Cumulative token boundaries preserve that source-order attribution
    // even when a request's timestamp is missing and it has no history point.
    let preturn_tokens = incoming.tokens_total.total_tokens.saturating_sub(
        incoming
            .turns
            .iter()
            .map(|turn| turn.tokens.total_tokens)
            .sum(),
    );
    let mut turns = incoming.turns.iter_mut();
    let mut turn = turns.next();
    let mut turn_end = preturn_tokens + turn.as_ref().map_or(0, |turn| turn.tokens.total_tokens);
    let mut restored_evidence = false;
    let mut new_evidence = false;
    for (event, previous) in incoming
        .tokens_history
        .iter_mut()
        .zip(&stored.tokens_history)
    {
        let observed = durations(&event.delta);
        let retained = durations(&previous.delta);
        let aggregate = event.delta.cache_creation_input_tokens;
        if observed == retained
            || aggregate != previous.delta.cache_creation_input_tokens
            || token_event_signature(event) != token_event_signature(previous)
        {
            continue;
        }
        let mut merged = (observed.0.max(retained.0), observed.1.max(retained.1));
        if merged.0.saturating_add(merged.1) > aggregate {
            merged = retained;
        }
        new_evidence |= merged != retained;
        if merged == observed {
            continue;
        }
        restored_evidence = true;
        (
            event.delta.cache_creation_5m_input_tokens,
            event.delta.cache_creation_1h_input_tokens,
        ) = merged;
        replace_cache_write_durations(&mut incoming.tokens_total, observed, merged)?;
        if let Some(model) = event
            .model
            .as_ref()
            .and_then(|model| incoming.tokens_by_model.get_mut(model))
        {
            replace_cache_write_durations(model, observed, merged)?;
        }
        if event.total_tokens > preturn_tokens {
            while event.total_tokens > turn_end && turn.is_some() {
                turn = turns.next();
                turn_end += turn.as_ref().map_or(0, |turn| turn.tokens.total_tokens);
            }
            if let Some(turn) = turn.as_mut() {
                replace_cache_write_durations(&mut turn.tokens, observed, merged)?;
            }
        }
    }
    if restored_evidence {
        incoming.category_totals = crate::telemetry::category_totals(&incoming.turns);
    }
    Ok((restored_evidence, new_evidence))
}

fn replace_cache_write_durations(
    total: &mut TokenTotals,
    observed: (u64, u64),
    merged: (u64, u64),
) -> Result<()> {
    let update = |count: u64, observed: u64, merged: u64| {
        count
            .checked_sub(observed)
            .and_then(|remainder| remainder.checked_add(merged))
            .context("Claude cache-write evidence does not match its token projection")
    };
    let five_minutes = update(total.cache_creation_5m_input_tokens, observed.0, merged.0)?;
    let one_hour = update(total.cache_creation_1h_input_tokens, observed.1, merged.1)?;
    if five_minutes.saturating_add(one_hour) > total.cache_creation_input_tokens {
        bail!("Claude cache-write evidence exceeds its projected total");
    }
    total.cache_creation_5m_input_tokens = five_minutes;
    total.cache_creation_1h_input_tokens = one_hour;
    Ok(())
}

fn store_token_events(
    transaction: &Transaction<'_>,
    key: &str,
    events: &[TokenHistoryPoint],
    backfill_cache_creation: bool,
    cache_durations_changed: bool,
    maintain_rollups: bool,
) -> Result<()> {
    let next_event_index: usize = transaction
        .query_row(
            "SELECT COALESCE(MAX(event_index) + 1, 0) FROM durable_token_events WHERE session_key = ?1",
            [key],
            |row| row.get::<_, i64>(0),
        )?
        .try_into()
        .context("stored token event index exceeded usize")?;

    // Schema-v1 rows did not retain direct request-input evidence. Backfill
    // it once when the source is next parsed, without replaying unchanged
    // normalized events on every later append.
    let missing_request_evidence: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM durable_token_events
         WHERE session_key = ?1 AND request_input_tokens IS NULL",
        [key],
        |row| row.get(0),
    )?;
    if missing_request_evidence > 0 {
        let mut update = transaction.prepare(
            "UPDATE durable_token_events SET request_input_tokens = ?3
             WHERE session_key = ?1 AND event_key = ?2 AND request_input_tokens IS NULL",
        )?;
        for event in events.iter().take(next_event_index) {
            let Some(request_input_tokens) = event.request_input_tokens else {
                continue;
            };
            update.execute(params![
                key,
                token_event_key(event),
                to_i64(request_input_tokens)?,
            ])?;
        }
    }

    let mut enriched_prefix = events
        .iter()
        .take(next_event_index)
        .filter(|event| event.delta.cache_creation_input_tokens > 0)
        .peekable();
    if (backfill_cache_creation || cache_durations_changed) && enriched_prefix.peek().is_some() {
        // Cache writes are outside event identity. Backfill the old Codex
        // aggregate or update Claude duration evidence on matching facts,
        // without replaying charges. Batch the lookups and refresh only the
        // hourly rows that actually changed.
        let mut update_fact = transaction.prepare(
            "UPDATE durable_token_events SET
               cache_creation_input_tokens = delta.value ->> 1,
               cache_creation_5m_input_tokens = delta.value ->> 2,
               cache_creation_1h_input_tokens = delta.value ->> 3
             FROM json_each(?2) AS delta
             WHERE session_key = ?1 AND event_key = delta.value ->> 0
               AND (delta.value ->> 1) <= input_tokens - cached_input_tokens
               AND ((?3 AND cache_creation_input_tokens = 0)
                 OR (?4 AND cache_creation_input_tokens = delta.value ->> 1
                   AND cache_creation_5m_input_tokens <= delta.value ->> 2
                   AND cache_creation_1h_input_tokens <= delta.value ->> 3
                   AND (cache_creation_5m_input_tokens < delta.value ->> 2
                     OR cache_creation_1h_input_tokens < delta.value ->> 3)))
             RETURNING timestamp_ms, model, service_tier",
        )?;
        let mut refresh_rollup = transaction.prepare(
            "INSERT INTO rollup_token_totals(
               session_key, hour_bucket, model, service_tier, input_tokens, cached_input_tokens,
               output_tokens, reasoning_output_tokens, total_tokens, cache_creation_input_tokens,
               cache_creation_5m_input_tokens, cache_creation_1h_input_tokens)
             SELECT ?1, ?2, ?3, ?4, SUM(input_tokens), SUM(cached_input_tokens),
               SUM(output_tokens), SUM(reasoning_output_tokens), SUM(total_tokens),
               SUM(cache_creation_input_tokens), SUM(cache_creation_5m_input_tokens),
               SUM(cache_creation_1h_input_tokens)
             FROM durable_token_events
             WHERE session_key = ?1
               AND timestamp_ms BETWEEN (?2 - 1) * 3600000 + 1 AND (?2 + 1) * 3600000 - 1
               AND timestamp_ms / 3600000 = ?2
               AND COALESCE(model, '') = ?3 AND COALESCE(service_tier, '') = ?4
             ON CONFLICT(session_key, hour_bucket, model, service_tier) DO UPDATE SET
               input_tokens = excluded.input_tokens,
               cached_input_tokens = excluded.cached_input_tokens,
               output_tokens = excluded.output_tokens,
               reasoning_output_tokens = excluded.reasoning_output_tokens,
               total_tokens = excluded.total_tokens,
               cache_creation_input_tokens = excluded.cache_creation_input_tokens,
               cache_creation_5m_input_tokens = excluded.cache_creation_5m_input_tokens,
               cache_creation_1h_input_tokens = excluded.cache_creation_1h_input_tokens",
        )?;
        while enriched_prefix.peek().is_some() {
            let mut batch = BTreeMap::new();
            for event in enriched_prefix.by_ref().take(256) {
                batch.entry(token_event_key(event)).or_insert((
                    to_i64(event.delta.cache_creation_input_tokens)?,
                    to_i64(event.delta.cache_creation_5m_input_tokens)?,
                    to_i64(event.delta.cache_creation_1h_input_tokens)?,
                ));
            }
            let encoded = serde_json::to_string(
                &batch
                    .into_iter()
                    .map(|(key, (total, five_minutes, one_hour))| {
                        (key, total, five_minutes, one_hour)
                    })
                    .collect::<Vec<_>>(),
            )?;
            let mut updated = update_fact.query(params![
                key,
                encoded,
                backfill_cache_creation,
                cache_durations_changed
            ])?;
            let mut touched_buckets = BTreeSet::new();
            while let Some(row) = updated.next()? {
                if !maintain_rollups {
                    continue;
                }
                let bucket = hour_bucket(row.get(0)?);
                let model = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                let tier = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                touched_buckets.insert((bucket, model, tier));
            }
            for (bucket, model, tier) in touched_buckets {
                refresh_rollup.execute(params![key, bucket, model, tier])?;
            }
        }
    }

    // Histories are append-only within one reconciled lineage, so only the
    // new suffix needs insertion. Preparing once also avoids reparsing the
    // statement for each new event.
    let mut insert_stmt = transaction.prepare(
        "INSERT OR IGNORE INTO durable_token_events(
           session_key, event_key, event_index, timestamp_ms, model, service_tier, request_input_tokens,
           cumulative_total_tokens, input_tokens, cached_input_tokens, output_tokens,
           reasoning_output_tokens, total_tokens, cache_creation_input_tokens,
           cache_creation_5m_input_tokens, cache_creation_1h_input_tokens)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT(session_key, event_key) DO NOTHING",
    )?;
    let mut backfill_req_stmt = transaction.prepare(
        "UPDATE durable_token_events
         SET request_input_tokens = ?3
         WHERE session_key = ?1 AND event_key = ?2",
    )?;
    let mut newly_inserted: Vec<&TokenHistoryPoint> = Vec::new();
    for (index, event) in events.iter().enumerate().skip(next_event_index) {
        let event_key = token_event_key(event);
        let req_input = event.request_input_tokens.map(to_i64).transpose()?;
        let inserted = insert_stmt.execute(params![
            key,
            event_key,
            i64::try_from(index).context("token event index exceeded SQLite integer range")?,
            event.timestamp.timestamp_millis(),
            event.model,
            event.service_tier,
            req_input,
            to_i64(event.total_tokens)?,
            to_i64(event.delta.input_tokens)?,
            to_i64(event.delta.cached_input_tokens)?,
            to_i64(event.delta.output_tokens)?,
            to_i64(event.delta.reasoning_output_tokens)?,
            to_i64(event.delta.total_tokens)?,
            to_i64(event.delta.cache_creation_input_tokens)?,
            to_i64(event.delta.cache_creation_5m_input_tokens)?,
            to_i64(event.delta.cache_creation_1h_input_tokens)?,
        ])?;
        if inserted > 0 {
            newly_inserted.push(event);
        } else if let Some(req_input) = req_input {
            backfill_req_stmt.execute(params![key, event_key, req_input])?;
        }
    }

    // Maintain the #107 hour-bucket token rollup incrementally, adding ONLY
    // events that were genuinely inserted above so `ON CONFLICT` collisions
    // never double-count into `rollup_token_totals`.
    if maintain_rollups && !newly_inserted.is_empty() {
        let mut upsert = transaction.prepare(
            "INSERT INTO rollup_token_totals(
               session_key, hour_bucket, model, service_tier,
               input_tokens, cached_input_tokens, output_tokens, reasoning_output_tokens, total_tokens,
               cache_creation_input_tokens, cache_creation_5m_input_tokens, cache_creation_1h_input_tokens)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_key, hour_bucket, model, service_tier) DO UPDATE SET
               input_tokens = input_tokens + excluded.input_tokens,
               cached_input_tokens = cached_input_tokens + excluded.cached_input_tokens,
               output_tokens = output_tokens + excluded.output_tokens,
               reasoning_output_tokens = reasoning_output_tokens + excluded.reasoning_output_tokens,
               total_tokens = total_tokens + excluded.total_tokens,
               cache_creation_input_tokens = cache_creation_input_tokens + excluded.cache_creation_input_tokens,
               cache_creation_5m_input_tokens = cache_creation_5m_input_tokens + excluded.cache_creation_5m_input_tokens,
               cache_creation_1h_input_tokens = cache_creation_1h_input_tokens + excluded.cache_creation_1h_input_tokens",
        )?;
        for event in newly_inserted {
            upsert.execute(params![
                key,
                hour_bucket(event.timestamp.timestamp_millis()),
                key_sentinel(event.model.as_deref()),
                key_sentinel(event.service_tier.as_deref()),
                to_i64(event.delta.input_tokens)?,
                to_i64(event.delta.cached_input_tokens)?,
                to_i64(event.delta.output_tokens)?,
                to_i64(event.delta.reasoning_output_tokens)?,
                to_i64(event.delta.total_tokens)?,
                to_i64(event.delta.cache_creation_input_tokens)?,
                to_i64(event.delta.cache_creation_5m_input_tokens)?,
                to_i64(event.delta.cache_creation_1h_input_tokens)?,
            ])?;
        }
    }
    Ok(())
}

fn tool_outcome_str(outcome: ToolOutcome) -> &'static str {
    match outcome {
        ToolOutcome::Pending => "pending",
        ToolOutcome::Success => "success",
        ToolOutcome::Failure => "failure",
        ToolOutcome::Unknown => "unknown",
    }
}

fn tool_outcome_from_str(value: &str) -> ToolOutcome {
    match value {
        "pending" => ToolOutcome::Pending,
        "success" => ToolOutcome::Success,
        "failure" => ToolOutcome::Failure,
        _ => ToolOutcome::Unknown,
    }
}

fn tool_kind_from_str(value: &str) -> ToolKind {
    match value {
        "read" => ToolKind::Read,
        "search" => ToolKind::Search,
        "mutation" => ToolKind::Mutation,
        "command" => ToolKind::Command,
        _ => ToolKind::Other,
    }
}

/// Replaces the `durable_tool_events` fact rows for one session, with no
/// rollup side effects. Used by the normal write path (via
/// [`store_tool_events`], which additionally rebuilds the rollups from the
/// same observations) and — deliberately without rollup maintenance — by the
/// legacy schema-v1/v2 fact backfill, which runs *before* the rollup tables
/// exist; the later v3->v4 migration step populates rollups for every
/// session from whatever `durable_tool_events` holds at that point, however
/// it got there, so backfilling rollups here would double-insert.
///
/// The `origin` column (issue #44) is present on `durable_tool_events` from
/// the moment the table exists — both the fresh-install (`version == 0`) and
/// legacy v1/v2->v3 `CREATE TABLE` declare it — so this always writes a real
/// value, including a value recovered from an old session snapshot's
/// `ToolObservation::origin` during the v1/v2 legacy backfill. A snapshot
/// captured before this dimension existed simply deserializes that field to
/// `Unknown` via its serde default, which this then persists like any other
/// value; a real pre-#44 database that already reached schema v6 takes the
/// v6->v7 `ALTER TABLE ... DEFAULT 'unknown'` path instead (see `migrate()`).
fn store_tool_event_facts(
    transaction: &Transaction<'_>,
    key: &str,
    observations: &[ToolObservation],
) -> Result<()> {
    transaction.execute(
        "DELETE FROM durable_tool_events WHERE session_key = ?1",
        [key],
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO durable_tool_events(session_key, timestamp_ms, model, kind, outcome, turn_id, target, duration_ms, output_bytes, origin)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for item in observations {
        insert.execute(params![
            key,
            item.timestamp.timestamp_millis(),
            item.model,
            item.kind.as_str(),
            tool_outcome_str(item.outcome),
            item.turn_id,
            item.target,
            item.duration_ms.map(|value| value as i64),
            to_i64(item.output_bytes)?,
            item.origin.as_str(),
        ])?;
    }
    Ok(())
}

/// Replaces the `durable_tool_dimension_events` fact rows for one session —
/// the issue #44 open-set dimensions (MCP server identity, shell command
/// family, language) — with no rollup side effects. Mirrors
/// `store_tool_event_facts`'s split from `store_tool_events`. One row per
/// (observation, dimension_kind, dimension_value): an MCP call naming two
/// servers writes two `mcp_server` rows; `shell_family`/`language`
/// contribute at most one row each. `context_source` (the fourth issue #44
/// dimension) has no fact rows at all — see `DIMENSION_SCHEMA_SQL`.
fn store_tool_dimension_facts(
    transaction: &Transaction<'_>,
    key: &str,
    observations: &[ToolObservation],
) -> Result<()> {
    transaction.execute(
        "DELETE FROM durable_tool_dimension_events WHERE session_key = ?1",
        [key],
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO durable_tool_dimension_events(session_key, timestamp_ms, model, dimension_kind, dimension_value, outcome, output_bytes, duration_ms)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for item in observations {
        let mut entries: Vec<(&str, &str)> = item
            .providers
            .iter()
            .map(|p| ("mcp_server", p.as_str()))
            .collect();
        if let Some(family) = &item.shell_family {
            entries.push(("shell_family", family.as_str()));
        }
        if let Some(language) = &item.language {
            entries.push(("language", language.as_str()));
        }
        for (kind, value) in entries {
            insert.execute(params![
                key,
                item.timestamp.timestamp_millis(),
                item.model,
                kind,
                value,
                tool_outcome_str(item.outcome),
                to_i64(item.output_bytes)?,
                item.duration_ms.map(|value| value as i64),
            ])?;
        }
    }
    Ok(())
}

/// Replaceable per-session materialization of tool observations, carrying
/// exactly the fields window-scoped `ToolMetrics` reconstruction needs, plus
/// the #107 hour-bucket rollups derived from the same observations. Unlike
/// token events these are not append-only: the snapshot-hash gate at the
/// call sites already limits rewrites to sessions that actually changed.
fn store_tool_events(
    transaction: &Transaction<'_>,
    key: &str,
    observations: &[ToolObservation],
    maintain_rollups: bool,
) -> Result<()> {
    store_tool_event_facts(transaction, key, observations)?;
    store_tool_dimension_facts(transaction, key, observations)?;
    // Skipped entirely in bulk-scan mode (issue #132): see the comment on
    // `store_token_events`'s equivalent guard. The four `rollup_*` tables
    // this would maintain are exactly what `rebuild_rollups_in_transaction`
    // recomputes wholesale once the scan completes.
    if !maintain_rollups {
        return Ok(());
    }
    transaction.execute(
        "DELETE FROM rollup_tool_metrics WHERE session_key = ?1",
        [key],
    )?;
    transaction.execute(
        "DELETE FROM rollup_mutation_chains WHERE session_key = ?1",
        [key],
    )?;
    transaction.execute(
        "DELETE FROM rollup_tool_dimensions WHERE session_key = ?1",
        [key],
    )?;
    // Rebuilt wholesale from the same observations just written above (this
    // path is a replace-all, not an append), so the rollups can never
    // observe a durable_tool_events row they did not also account for.
    let mut tool_metrics: HashMap<(i64, String), ToolMetrics> = HashMap::new();
    let mut chain_counts: HashMap<(i64, String, String, String), u64> = HashMap::new();
    let mut dimension_metrics: HashMap<(i64, String, String), ToolDimensionMetrics> =
        HashMap::new();
    for item in observations {
        let bucket = hour_bucket(item.timestamp.timestamp_millis());
        let model = key_sentinel(item.model.as_deref()).to_owned();
        crate::telemetry::accumulate_observation(
            tool_metrics.entry((bucket, model.clone())).or_default(),
            item,
        );
        if item.kind == ToolKind::Mutation {
            let turn = key_sentinel(item.turn_id.as_deref()).to_owned();
            let target = key_sentinel(item.target.as_deref()).to_owned();
            *chain_counts
                .entry((bucket, model, turn, target))
                .or_insert(0) += 1;
        }
        for provider in &item.providers {
            crate::telemetry::accumulate_dimension_call(
                dimension_metrics
                    .entry((bucket, "mcp_server".to_owned(), provider.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
        if let Some(family) = &item.shell_family {
            crate::telemetry::accumulate_dimension_call(
                dimension_metrics
                    .entry((bucket, "shell_family".to_owned(), family.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
        if let Some(language) = &item.language {
            crate::telemetry::accumulate_dimension_call(
                dimension_metrics
                    .entry((bucket, "language".to_owned(), language.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
    }
    if !dimension_metrics.is_empty() {
        let mut insert_dimensions = transaction.prepare(
            "INSERT INTO rollup_tool_dimensions(session_key, hour_bucket, dimension_kind, dimension_value, calls, failures, output_bytes, duration_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for ((bucket, kind, value), metrics) in &dimension_metrics {
            insert_dimensions.execute(params![
                key,
                bucket,
                kind,
                value,
                to_i64(metrics.calls)?,
                to_i64(metrics.failures)?,
                to_i64(metrics.output_bytes)?,
                to_i64(metrics.duration_ms)?,
            ])?;
        }
    }
    if !tool_metrics.is_empty() {
        let mut insert_metrics = transaction.prepare(
            "INSERT INTO rollup_tool_metrics(
               session_key, hour_bucket, model, calls, reads, searches, mutations, commands, other,
               successes, failures, unknown, duration_ms, output_bytes,
               core_origin_calls, mcp_origin_calls, provider_origin_calls, unknown_origin_calls)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        )?;
        for ((bucket, model), metrics) in &tool_metrics {
            insert_metrics.execute(params![
                key,
                bucket,
                model,
                to_i64(metrics.calls)?,
                to_i64(metrics.reads)?,
                to_i64(metrics.searches)?,
                to_i64(metrics.mutations)?,
                to_i64(metrics.commands)?,
                to_i64(metrics.other)?,
                to_i64(metrics.successes)?,
                to_i64(metrics.failures)?,
                to_i64(metrics.unknown)?,
                to_i64(metrics.duration_ms)?,
                to_i64(metrics.output_bytes)?,
                to_i64(metrics.core_origin_calls)?,
                to_i64(metrics.mcp_origin_calls)?,
                to_i64(metrics.provider_origin_calls)?,
                to_i64(metrics.unknown_origin_calls)?,
            ])?;
        }
    }
    if !chain_counts.is_empty() {
        let mut insert_chains = transaction.prepare(
            "INSERT INTO rollup_mutation_chains(session_key, hour_bucket, model, turn_id, target, mutation_count)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for ((bucket, model, turn, target), count) in &chain_counts {
            insert_chains.execute(params![key, bucket, model, turn, target, to_i64(*count)?])?;
        }
    }
    Ok(())
}

/// Replaceable per-session materialization of optimization findings, carrying
/// the fields window-scoped counts and `OptimizationSummary` need.
fn store_finding_events(
    transaction: &Transaction<'_>,
    key: &str,
    findings: &[OptimizationFinding],
) -> Result<()> {
    transaction.execute(
        "DELETE FROM durable_finding_events WHERE session_key = ?1",
        [key],
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO durable_finding_events(session_key, timestamp_ms, rule_id, severity, avoidable_calls)
         VALUES(?1, ?2, ?3, ?4, ?5)",
    )?;
    for finding in findings {
        insert.execute(params![
            key,
            finding.timestamp.map(|value| value.timestamp_millis()),
            finding.rule_id,
            finding.severity,
            to_i64(finding.avoidable_calls)?,
        ])?;
    }
    Ok(())
}

fn token_event_key(event: &TokenHistoryPoint) -> String {
    stable_hash(&token_event_signature(event))
}

fn refresh_collision_flags(transaction: &Transaction<'_>, identity: &str) -> Result<()> {
    let count: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM durable_sessions d
         WHERE identity_key = ?1 AND (fingerprint_is_final = 1 OR EXISTS (
           SELECT 1 FROM durable_token_events e WHERE e.session_key=d.session_key))",
        [identity],
        |row| row.get(0),
    )?;
    transaction.execute(
        "UPDATE durable_sessions SET collision = ?2 WHERE identity_key = ?1",
        params![identity, (count > 1) as i64],
    )?;
    Ok(())
}

fn load_one(connection: &Connection, key: &str) -> Result<StoredSession> {
    load_one_controlled(connection, key, None)
}

fn load_one_controlled(
    connection: &Connection,
    key: &str,
    control: Option<&QueryControl>,
) -> Result<StoredSession> {
    if let Some(control) = control {
        control.consume_row()?;
    }
    let (
        identity_key,
        fingerprint,
        collision,
        raw,
        thread_name_overlay_set,
        thread_name_overlay,
        state,
    ): (String, String, bool, Vec<u8>, bool, Option<String>, String) = connection.query_row(
        "SELECT d.identity_key, d.first_event_fingerprint, d.collision, s.session_json,
                d.thread_name_overlay_set, d.thread_name_overlay, d.lifecycle
         FROM durable_sessions d JOIN session_snapshots s
           ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
         WHERE d.session_key = ?1",
        [key],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    let mut session: Session = serde_json::from_slice(&raw)
        .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
    apply_thread_name_overlay(&mut session, thread_name_overlay_set, thread_name_overlay);
    let mut statement = connection.prepare(
        "SELECT path, present, first_seen_at_ms, last_seen_at_ms FROM source_locations
         WHERE session_key = ?1 ORDER BY path",
    )?;
    let locations = statement
        .query_map([key], |row| {
            Ok(SourceLocation {
                path: row.get(0)?,
                present: row.get(1)?,
                first_seen_at_ms: row.get(2)?,
                last_seen_at_ms: row.get(3)?,
            })
        })?
        .collect_bounded(control)?;
    let available = locations.iter().any(|location| location.present);
    session.storage_id = key.to_owned();
    session.lifecycle = lifecycle::decode_lifecycle(&state)?;
    session.source_availability = if available {
        SourceAvailability::Present
    } else {
        SourceAvailability::Missing
    };
    if let Some(location) = locations
        .iter()
        .filter(|location| location.present)
        .max_by_key(|location| location.last_seen_at_ms)
        .or_else(|| {
            locations
                .iter()
                .max_by_key(|location| location.last_seen_at_ms)
        })
    {
        session.file_path = location.path.clone();
    }
    Ok(StoredSession {
        key: key.to_owned(),
        identity_key,
        first_event_fingerprint: fingerprint,
        available,
        collision,
        locations,
        session,
    })
}

fn provider_identity(session: &Session) -> Result<String> {
    if session.id.trim().is_empty() {
        bail!("cannot archive a session without a provider session id");
    }
    Ok(session.effective_storage_id())
}

fn first_event_fingerprint(session: &Session) -> String {
    let first_turn = session.turns.first();
    let first = match &session.gemini_source {
        Some(source) => source.first_legacy_event.as_ref().map(Cow::Borrowed),
        None => legacy_token_events(session).next(),
    };
    let first_event = first.as_deref();
    let value = format!(
        "v1\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        session.started_at.timestamp_millis(),
        first_turn
            .map(|turn| turn.turn_id.as_str())
            .unwrap_or_default(),
        first_event
            .map(|event| event.timestamp.timestamp_millis())
            .unwrap_or_default(),
        first_event
            .and_then(|event| event.model.as_deref())
            .unwrap_or_default(),
        first_event
            .map(|event| event.total_tokens)
            .unwrap_or_default(),
        first_event
            .map(|event| event.delta.total_tokens)
            .unwrap_or_default(),
        first_event
            .map(|event| event.delta.input_tokens)
            .unwrap_or_default(),
    );
    format!("first-{}", stable_hash(&value))
}

fn is_legacy_claude_subagent(session: &Session) -> bool {
    session.harness == claude_code_provider_id()
        && session.source.as_deref() == Some("subagent")
        && session.subagent_id_is_path_fallback
        && session
            .parent_thread_id
            .as_deref()
            .is_some_and(|parent| !parent.trim().is_empty())
}

fn checkpoint_token_events(session: &Session) -> &[TokenHistoryPoint] {
    session
        .codex_usage_lineage
        .as_ref()
        .map(|lineage| lineage.checkpoint_events.as_slice())
        .unwrap_or(&session.tokens_history)
}

/// Reconstructs only the identity fields an older parser would have emitted.
fn legacy_token_events(session: &Session) -> impl Iterator<Item = Cow<'_, TokenHistoryPoint>> {
    checkpoint_token_events(session)
        .iter()
        .enumerate()
        .filter_map(
            |(index, event)| match session.legacy_token_deltas.get(&index) {
                None => Some(Cow::Borrowed(event)),
                Some(None) => None,
                Some(Some(legacy)) => {
                    let mut point = event.clone();
                    if legacy.model_was_missing {
                        point.model = None;
                    }
                    point.delta = legacy.delta.clone();
                    Some(Cow::Owned(point))
                }
            },
        )
}

fn source_histories_match(incoming: &Session, stored: &Session, stored_format: i64) -> bool {
    if stored_format == 1
        && (!incoming.legacy_token_deltas.is_empty() || !stored.legacy_token_deltas.is_empty())
    {
        return legacy_token_events(incoming)
            .zip(legacy_token_events(stored))
            .all(|(left, right)| token_event_signature(&left) == token_event_signature(&right));
    }
    if stored_format == CODEX_RESPONSE_SNAPSHOT_FORMAT {
        if let (Some(left), Some(right)) =
            (&incoming.codex_usage_lineage, &stored.codex_usage_lineage)
        {
            let shared = incoming
                .tokens_history
                .len()
                .min(stored.tokens_history.len());
            return left
                .response_ids
                .range(..shared)
                .eq(right.response_ids.range(..shared))
                && histories_share_lineage(&incoming.tokens_history, &stored.tokens_history);
        }
    }
    histories_share_lineage(
        checkpoint_token_events(incoming),
        checkpoint_token_events(stored),
    )
}

fn checkpoint_upgrade_covers_snapshot(incoming: &Session, stored: &Session, format: i64) -> bool {
    let (checkpoint_count, stored_count) = if format == 1 {
        (
            legacy_token_events(incoming).count(),
            stored.tokens_history.len(),
        )
    } else {
        (
            checkpoint_token_events(incoming).len(),
            checkpoint_token_events(stored).len(),
        )
    };
    checkpoint_count >= stored_count
        && incoming.last_event_at >= stored.last_event_at
        && !(incoming.turns.is_empty() && !stored.turns.is_empty())
        && provisional_metadata_matches_inner(incoming, stored, true)
        && source_histories_match(incoming, stored, format)
}

fn histories_share_lineage(left: &[TokenHistoryPoint], right: &[TokenHistoryPoint]) -> bool {
    left.iter()
        .zip(right)
        .all(|(left, right)| token_event_signature(left) == token_event_signature(right))
}

fn provisional_metadata_matches(incoming: &Session, stored: &Session) -> bool {
    provisional_metadata_matches_inner(incoming, stored, false)
}

fn provisional_metadata_matches_inner(
    incoming: &Session,
    stored: &Session,
    allow_turn_start_change: bool,
) -> bool {
    if incoming.harness != stored.harness || incoming.started_at != stored.started_at {
        return false;
    }
    if !optional_metadata_matches(&incoming.parent_thread_id, &stored.parent_thread_id)
        || !optional_metadata_matches(&incoming.forked_from_id, &stored.forked_from_id)
        || !optional_metadata_matches(&incoming.agent_path, &stored.agent_path)
        || !optional_metadata_matches(&incoming.first_user_message, &stored.first_user_message)
    {
        return false;
    }
    match (incoming.turns.first(), stored.turns.first()) {
        (Some(incoming), Some(stored)) => {
            incoming.turn_id == stored.turn_id
                && (allow_turn_start_change
                    || optional_metadata_matches(&incoming.started_at, &stored.started_at))
                && optional_metadata_matches(&incoming.user_message, &stored.user_message)
        }
        _ => true,
    }
}

fn optional_metadata_matches<T: PartialEq>(left: &Option<T>, right: &Option<T>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

fn history_lineage<'a>(events: impl Iterator<Item = Cow<'a, TokenHistoryPoint>>) -> String {
    let mut value = String::new();
    for event in events {
        value.push_str(&token_event_signature(&event));
        value.push('\u{1e}');
    }
    // Include the empty history marker so provisional sessions do not share a
    // collision suffix with an actual, but unusually small, event sequence.
    if value.is_empty() {
        value.push_str("empty");
    }
    stable_hash(&value)
}

/// An artifact is normally identified by provider identity plus event
/// lineage. Two genuine sessions can have identical token events but differ
/// in their first turn. Keep the first artifact's owner, and give the other
/// durable key a deterministic disambiguated artifact instead of allowing a
/// source location to point through another session's artifact.
fn source_artifact_key(
    transaction: &Transaction<'_>,
    identity: &str,
    session: &Session,
    durable_key: &str,
) -> Result<String> {
    let lineage = history_lineage(legacy_token_events(session));
    let base = format!(
        "artifact-{}",
        stable_hash(&format!("{identity}\u{1f}{lineage}"))
    );
    let owner: Option<String> = transaction
        .query_row(
            "SELECT session_key FROM source_artifacts WHERE artifact_key = ?1",
            [&base],
            |row| row.get(0),
        )
        .optional()?;
    if owner.as_deref().is_none_or(|owner| owner == durable_key) {
        return Ok(base);
    }
    let distinct = format!(
        "artifact-{}",
        stable_hash(&format!("{identity}\u{1f}{lineage}\u{1f}{durable_key}"))
    );
    let distinct_owner: Option<String> = transaction
        .query_row(
            "SELECT session_key FROM source_artifacts WHERE artifact_key = ?1",
            [&distinct],
            |row| row.get(0),
        )
        .optional()?;
    if distinct_owner
        .as_deref()
        .is_some_and(|owner| owner != durable_key)
    {
        bail!("source artifact hash collision");
    }
    Ok(distinct)
}

fn token_event_signature(event: &TokenHistoryPoint) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        event.timestamp.timestamp_millis(),
        event.model.as_deref().unwrap_or_default(),
        event.service_tier.as_deref().unwrap_or_default(),
        event.total_tokens,
        event.delta.input_tokens,
        event.delta.cached_input_tokens,
        event.delta.output_tokens,
        event.delta.reasoning_output_tokens,
    )
}

fn source_snapshot_is_monotonic(incoming: &Session, current: &Session) -> bool {
    incoming.tokens_history.len() > current.tokens_history.len()
        || (incoming.tokens_history.len() == current.tokens_history.len()
            && incoming.last_event_at >= current.last_event_at
            && !(incoming.turns.is_empty() && !current.turns.is_empty()))
}

fn stable_hash(value: &str) -> String {
    stable_hash_bytes(value.as_bytes())
}

/// FNV-1a is sufficient for deterministic local reconciliation keys. It is
/// not used as a security boundary and avoids adding a hashing dependency.
fn stable_hash_bytes(bytes: &[u8]) -> String {
    format!("{:016x}", crate::stable_hash::fnv1a64(bytes))
}

fn load_project_overrides(connection: &Connection) -> Result<HashMap<String, ProjectOverrideRow>> {
    load_project_overrides_controlled(connection, None)
}

fn load_project_overrides_controlled(
    connection: &Connection,
    control: Option<&QueryControl>,
) -> Result<HashMap<String, ProjectOverrideRow>> {
    let mut statement = connection.prepare(
        "SELECT project_key, display_label, canonical_project_key FROM project_overrides",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(ProjectOverrideRow {
                project_key: row.get(0)?,
                display_label: row.get(1)?,
                canonical_project_key: row.get(2)?,
            })
        })?
        .collect_bounded(control)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.project_key.clone(), row))
        .collect())
}

/// Deletes an override row once it carries neither an alias nor a merge
/// redirect, so a cleared alias or unmerge does not leave empty clutter.
fn prune_empty_project_override(connection: &Connection, project_key: &str) -> Result<()> {
    connection.execute(
        "DELETE FROM project_overrides
         WHERE project_key = ?1 AND display_label IS NULL AND canonical_project_key IS NULL",
        [project_key],
    )?;
    Ok(())
}

/// Chases `canonical_project_key` redirects to the final, non-redirected
/// project key. Cycle-safe: a chain that revisits a key it has already
/// visited (which `merge_project`'s own validation prevents in the normal
/// path, but a hand-edited database might not) stops at the repeated key
/// rather than looping forever.
pub fn resolve_canonical_project_key(
    overrides: &HashMap<String, ProjectOverrideRow>,
    start: &str,
) -> String {
    let mut current = start.to_string();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        match overrides
            .get(&current)
            .and_then(|row| row.canonical_project_key.clone())
        {
            Some(next) if next != current => current = next,
            _ => break,
        }
    }
    current
}

/// Whether following `canonical_project_key` redirects from `start` ever
/// reaches `target`. Used by `merge_project` to reject a merge that would
/// otherwise create a cycle.
fn project_key_reaches(
    overrides: &HashMap<String, ProjectOverrideRow>,
    start: &str,
    target: &str,
) -> bool {
    let mut current = start.to_string();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        if current == target {
            return true;
        }
        match overrides
            .get(&current)
            .and_then(|row| row.canonical_project_key.clone())
        {
            Some(next) if next != current => current = next,
            _ => return false,
        }
    }
    false
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).context("token count exceeded SQLite integer range")
}

fn count(connection: &Connection, query: &str) -> Result<usize> {
    let count: i64 = connection.query_row(query, [], |row| row.get(0))?;
    usize::try_from(count).context("history-store count exceeded usize")
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` after [`HistoryStore::vacuum`]'s
/// `VACUUM` and handles the result deliberately (issue #167). The pragma
/// does not error to report contention — it returns one row
/// `(busy, log, checkpointed)` where `busy = 1` means a concurrent
/// connection prevented the checkpoint (or its truncation) from completing.
/// That is a real, expected condition for this app specifically:
/// [`HistoryStore::open_reader`] deliberately opens dedicated read
/// connections for aggregation so long scans don't queue behind the writer
/// mutex, and any of them holding an open read transaction at the moment
/// this runs can block a TRUNCATE checkpoint the same way a long-lived
/// reader did on the real install that reported this issue.
///
/// This retries a bounded number of times with a short sleep rather than
/// giving up immediately: an `open_reader` connection here is scoped to one
/// query and then dropped, not held open indefinitely, so a blocking reader
/// is expected to clear within a second or two, and a short wait converts a
/// common transient race into a fully-completed checkpoint instead of a
/// permanently oversized WAL. If it is still busy after retrying, this
/// deliberately does not fail `vacuum()`: the `VACUUM` itself already
/// committed a real, durable size reduction, and discarding that result
/// over an incomplete checkpoint would turn one honest partial success into
/// a reported failure of work that actually happened. Instead it is logged
/// (so it is visible in diagnostics, not silently swallowed), and the
/// caller's own before/after [`HistoryStore::database_footprint`] bytes
/// (issue #167 point 3) carry the honest outcome either way: if the
/// checkpoint did not fully complete, the WAL byte count the UI reports
/// says so directly, rather than a success message papering over it. A
/// later passive checkpoint — or simply quitting the app, per the issue's
/// own documented workaround — still folds the WAL in.
///
/// A genuine SQL/I-O error from the pragma itself (as opposed to a reported
/// `busy`) is different: that can indicate a real problem with the
/// database, so it propagates like any other `rusqlite` error instead of
/// being swallowed.
fn checkpoint_after_vacuum(connection: &Connection) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    const RETRY_DELAY: Duration = Duration::from_millis(200);

    for attempt in 1..=MAX_ATTEMPTS {
        let (busy, log, checkpointed): (i64, i64, i64) =
            connection.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        if busy == 0 {
            tracing::debug!(
                "post-VACUUM wal_checkpoint(TRUNCATE) completed on attempt {attempt}/{MAX_ATTEMPTS}: \
                 log={log} checkpointed={checkpointed}"
            );
            return Ok(());
        }
        tracing::debug!(
            "post-VACUUM wal_checkpoint(TRUNCATE) attempt {attempt}/{MAX_ATTEMPTS} was blocked by \
             a concurrent reader: busy={busy} log={log} checkpointed={checkpointed}"
        );
        if attempt < MAX_ATTEMPTS {
            std::thread::sleep(RETRY_DELAY);
        }
    }
    tracing::warn!(
        "post-VACUUM wal_checkpoint(TRUNCATE) did not complete after {MAX_ATTEMPTS} attempts; a \
         concurrent reader kept blocking it. The WAL was not fully folded back into the main \
         file — VACUUM's own size reduction is still durable, but disk usage will stay elevated \
         until a later checkpoint or app restart reclaims it."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        CategoryMetric, OptimizationFinding, RateLimitSnapshotPoint, TokenTotals, ToolMetrics,
        ToolObservation, TurnInfo,
    };
    use crate::provider::codex_provider_id;
    use chrono::{DateTime, Utc};
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use tempfile::tempdir;

    #[test]
    fn readonly_queries_do_not_create_migrate_or_write() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing").join("history.sqlite3");
        assert!(HistoryStore::open_read_only(&missing, QueryControl::default()).is_err());
        assert!(!missing.parent().unwrap().exists());
        let path = directory.path().join("history.sqlite3");
        drop(HistoryStore::open(&path).unwrap());
        let before = std::fs::read(&path).unwrap();
        let reader = HistoryStore::open_read_only(&path, QueryControl::default()).unwrap();
        assert_eq!(reader.session_count().unwrap(), 0);
        assert!(reader
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO history_meta(key,value) VALUES ('not-allowed','1')",
                []
            )
            .is_err());
        drop(reader);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("PRAGMA user_version = 9").unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        let error = HistoryStore::open_read_only(&path, QueryControl::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("schema 9"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn readonly_queries_reject_unreconciled_ledger() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let store = HistoryStore::open(&path).unwrap();
        store
            .observe(Path::new("synthetic.jsonl"), &session("one", 100), 1)
            .unwrap();
        store
            .connection()
            .unwrap()
            .execute("UPDATE durable_sessions SET ledger_dirty = 1", [])
            .unwrap();
        let error = HistoryStore::open_read_only(&path, QueryControl::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("unreconciled"));
    }

    #[test]
    fn readonly_queries_do_not_recover_stale_rollups_or_downgrade_newer_schema() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        writer
            .observe_bulk(Path::new("stale.jsonl"), &session("stale", 100), 1)
            .unwrap();
        let error = HistoryStore::open_read_only(&path, QueryControl::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("rollups are still preparing"));
        assert!(writer.rollups_are_stale().unwrap());
        writer
            .connection()
            .unwrap()
            .execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
            .unwrap();
        let error = HistoryStore::open_read_only(&path, QueryControl::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("update Odometer"));
        assert_eq!(
            writer
                .connection()
                .unwrap()
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION + 1
        );
    }

    #[test]
    fn mirror_listing_cannot_bypass_query_budgets() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let mut fixture = session("mirror", 100);
        writer
            .observe(Path::new("codex.jsonl"), &fixture, 1)
            .unwrap();
        fixture.harness = claude_code_provider_id();
        fixture.storage_id = crate::model::storage_id_for_session(&fixture.harness, &fixture.id);
        writer
            .observe(Path::new("claude.jsonl"), &fixture, 1)
            .unwrap();
        writer.connection().unwrap().execute("UPDATE durable_sessions SET first_event_fingerprint = 'synthetic-shared-fingerprint'", []).unwrap();
        let mut control = QueryControl::default();
        control.max_sessions = 1;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert!(reader
            .mirrored_session_groups()
            .unwrap_err()
            .to_string()
            .contains("session limit"));
        let mut control = QueryControl::default();
        control.max_rows = 1;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert!(reader
            .mirrored_session_groups()
            .unwrap_err()
            .to_string()
            .contains("row limit"));
    }

    #[test]
    fn query_reader_keeps_a_snapshot_while_writer_commits() {
        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        store
            .observe(Path::new("first.jsonl"), &session("first", 100), 1)
            .unwrap();
        let reader = store.open_reader().unwrap();
        let count = || {
            reader
                .query_row("SELECT COUNT(*) FROM durable_sessions", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count(), 1);
        store
            .observe(Path::new("second.jsonl"), &session("second", 200), 1)
            .unwrap();
        assert_eq!(count(), 1, "one read transaction must not mix two commits");
        assert_eq!(store.session_count().unwrap(), 2);
    }

    #[test]
    fn readonly_request_reuses_one_snapshot_across_query_helpers() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let first = writer
            .observe(Path::new("first.jsonl"), &session("first", 100), 1)
            .unwrap();
        let reader = HistoryStore::open_read_only(&path, QueryControl::default()).unwrap();
        let keys = reader.session_keys().unwrap();
        writer
            .observe(Path::new("second.jsonl"), &session("second", 200), 1)
            .unwrap();
        assert_eq!(reader.session_count().unwrap(), 1);
        assert_eq!(reader.session_keys().unwrap(), keys);
        let ranges = reader.range_totals_multi(&keys, &[(None, None)]).unwrap();
        assert_eq!(ranges[0].len(), 1);
        assert!(ranges[0].contains_key(&first.key));
        assert_eq!(reader.provider_stats().unwrap()[0].durable_sessions, 1);
        assert_eq!(writer.session_count().unwrap(), 2);
    }

    #[test]
    fn quota_snapshot_reads_bound_source_locations_too() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let fixture = session("locations", 100);
        let stored = writer
            .observe(Path::new("first.jsonl"), &fixture, 1)
            .unwrap();
        writer
            .observe(Path::new("second.jsonl"), &fixture, 1)
            .unwrap();
        let mut control = QueryControl::default();
        control.max_rows = 2;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert!(reader
            .load_many(&[stored.key])
            .unwrap_err()
            .chain()
            .any(|e| e.to_string().contains("row limit")));
    }

    #[test]
    fn query_sql_progress_interrupts_cancellation_and_deadline() {
        const SLOW: &str = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<10000000) SELECT SUM(x) FROM n";
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        drop(HistoryStore::open(&path).unwrap());
        let control = QueryControl::default();
        let store = HistoryStore::open_read_only(&path, control.clone()).unwrap();
        let connection = store.open_reader().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(10));
                control.cancel();
            });
            let error = connection
                .query_row(SLOW, [], |row| row.get::<_, i64>(0))
                .unwrap_err();
            assert!(error.to_string().contains("interrupted"));
        });
        assert!(store
            .session_count()
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        let store = HistoryStore::open_read_only(
            &path,
            QueryControl::with_timeout(Duration::from_millis(50)),
        )
        .unwrap();
        let error = store
            .open_reader()
            .unwrap()
            .query_row(SLOW, [], |row| row.get::<_, i64>(0))
            .unwrap_err();
        assert!(error.to_string().contains("interrupted"));
        assert_eq!(
            HistoryStore::open_read_only(&path, QueryControl::default())
                .unwrap()
                .session_count()
                .unwrap(),
            0
        );
    }

    #[test]
    fn bounded_queries_reject_sessions_windows_and_large_histories() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let mut fixture = session("bounded", 100);
        let point = fixture.tokens_history[0].clone();
        fixture.tokens_history = (0..100)
            .map(|hour| {
                let mut event = point.clone();
                event.timestamp += chrono::Duration::hours(hour);
                event
            })
            .collect();
        let stored = writer
            .observe(Path::new("bounded.jsonl"), &fixture, 1)
            .unwrap();
        let mut control = QueryControl::default();
        control.max_sessions = 0;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert!(reader
            .session_keys()
            .unwrap_err()
            .to_string()
            .contains("session limit"));
        let mut control = QueryControl::default();
        control.max_windows = 1;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert_eq!(
            reader
                .range_totals_multi(
                    std::slice::from_ref(&stored.key),
                    &[(None, None), (None, None)]
                )
                .unwrap_err()
                .downcast_ref::<AccountingIntegrityError>(),
            Some(&AccountingIntegrityError::Unverified)
        );
        let mut control = QueryControl::default();
        control.max_rows = 4;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert_eq!(
            reader
                .range_totals_multi(&[stored.key], &[(None, None)])
                .unwrap_err()
                .downcast_ref::<AccountingIntegrityError>(),
            Some(&AccountingIntegrityError::Unverified)
        );
    }

    #[test]
    fn narrow_windows_budget_only_selected_rows_and_preserve_window_semantics() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let base = timestamp("2026-01-01T00:00:00Z");
        let mut fixture = session("long-history", 100);
        let template = fixture.tokens_history[0].clone();
        fixture.tokens_history.clear();
        for hour in 0..120 {
            let at = base + chrono::Duration::hours(hour) + chrono::Duration::minutes(30);
            let mut point = template.clone();
            point.timestamp = at;
            fixture.tokens_history.push(point);
            fixture.tool_observations.push(tool_with_dimensions(
                &at.to_rfc3339(),
                ToolKind::Mutation,
                ToolOutcome::Success,
                Some("gpt-test"),
                Some("turn"),
                Some("synthetic.rs"),
                ToolOrigin::Mcp,
                &["synthetic-server"],
                None,
                Some("rust"),
            ));
            fixture.optimization_findings.push(OptimizationFinding {
                timestamp: Some(at),
                rule_id: "synthetic-rule".into(),
                ..Default::default()
            });
        }
        fixture.optimization_findings.push(OptimizationFinding {
            timestamp: None,
            rule_id: "undated-rule".into(),
            ..Default::default()
        });
        let mut tool_only = session("tool-only", 0);
        tool_only.tokens_history.clear();
        tool_only.tool_observations.push(tool(
            &(base + chrono::Duration::hours(150) + chrono::Duration::minutes(30)).to_rfc3339(),
            ToolKind::Read,
            ToolOutcome::Success,
            None,
            None,
            None,
        ));
        let fixtures = [fixture, tool_only];
        let keys: Vec<_> = fixtures
            .iter()
            .enumerate()
            .map(|(index, fixture)| {
                writer
                    .observe(Path::new(&format!("window-{index}.jsonl")), fixture, 1)
                    .unwrap()
                    .key
            })
            .collect();
        let window = |first, last| {
            (
                Some(base + chrono::Duration::minutes(first)),
                Some(base + chrono::Duration::minutes(last)),
            )
        };
        let windows = [
            window(15, 225),
            window(5775, 5985),
            window(9015, 9045),
            window(18000, 18060),
        ];
        let mut control = QueryControl::default();
        control.max_rows = 100;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        let actual = reader.range_totals_multi(&keys, &windows).unwrap();
        for (key, fixture) in keys.iter().zip(&fixtures) {
            for (window, expected) in actual.iter().zip(fixture.range_totals_multi(&windows)) {
                if crate::commands::range_has_data(&expected) {
                    assert_eq!(
                        serde_json::to_value(&window[key]).unwrap(),
                        serde_json::to_value(expected).unwrap()
                    );
                } else {
                    assert!(!window.contains_key(key));
                }
            }
        }
        assert!(actual[3].is_empty());
        assert_eq!(actual[2][&keys[1]].tool_metrics.calls, 1);
        let all = HistoryStore::open_read_only(&path, QueryControl::default())
            .unwrap()
            .range_totals_multi(&keys, &[(None, None)])
            .unwrap();
        assert_eq!(
            all[0][&keys[0]].optimization_summary.by_rule["undated-rule"],
            1
        );
    }

    #[test]
    fn project_override_listing_observes_row_budget() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        for key in ["project-one", "project-two", "project-three"] {
            writer
                .set_project_alias(key, Some("synthetic-alias"))
                .unwrap();
        }
        let mut control = QueryControl::default();
        control.max_rows = 2;
        let reader = HistoryStore::open_read_only(&path, control).unwrap();
        assert!(reader
            .list_project_overrides()
            .unwrap_err()
            .to_string()
            .contains("row limit"));
    }

    #[test]
    fn token_aggregate_does_not_price_a_key_without_session_identity() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let mut invalid = session("invalid-storage-key", 100);
        invalid.storage_id = "codex:".into();
        writer
            .observe(Path::new("invalid-key.jsonl"), &invalid, 1)
            .unwrap();
        writer
            .observe(Path::new("valid-key.jsonl"), &session("valid", 200), 1)
            .unwrap();
        let reader = HistoryStore::open_read_only(&path, QueryControl::default()).unwrap();
        let ranges = reader.token_totals_by_provider(None, None).unwrap();
        assert_eq!(ranges["codex"].tokens, totals(200));
        assert_eq!(ranges["unknown"].tokens, totals(100));
        let stats = reader.provider_stats().unwrap();
        assert_eq!(
            stats
                .iter()
                .find(|row| row.provider == "unknown")
                .unwrap()
                .durable_sessions,
            1
        );
        let report = crate::query::statusline_report(
            &reader,
            &crate::rates::RateCard::default(),
            timestamp("2026-01-01T12:00:00Z"),
            chrono::FixedOffset::east_opt(0).unwrap(),
        )
        .unwrap();
        let unknown = report
            .providers
            .iter()
            .find(|row| row.harness.is_none())
            .unwrap();
        assert!(unknown.pricing.is_none());
        assert!(!unknown.pricing_complete);
    }

    #[test]
    fn statusline_and_provider_stats_never_parse_large_snapshot_blobs() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let fixture = session("opaque-snapshot", 100);
        writer
            .observe(Path::new("opaque.jsonl"), &fixture, 1)
            .unwrap();
        let expected = writer.token_totals_by_provider(None, None).unwrap();
        writer
            .connection()
            .unwrap()
            .execute(
                "UPDATE session_snapshots SET session_json = zeroblob(1048576)",
                [],
            )
            .unwrap();
        let reader = HistoryStore::open_read_only(&path, QueryControl::default()).unwrap();
        assert_eq!(reader.session_count().unwrap(), 1);
        assert_eq!(reader.provider_stats().unwrap()[0].models, vec!["gpt-test"]);
        assert_eq!(
            reader.token_totals_by_provider(None, None).unwrap()["codex"].tokens,
            expected["codex"].tokens
        );
    }

    #[test]
    fn category_projection_ignores_full_session_fields_and_defaults_old_categories() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        writer
            .observe(Path::new("category.jsonl"), &session("category", 100), 1)
            .unwrap();
        let raw = br#"{"started_at":"2026-01-01T00:00:00Z","last_event_at":"2026-01-01T01:00:00Z","tokens_history":"not a Session history","turns":false}"#;
        writer
            .connection()
            .unwrap()
            .execute(
                "UPDATE session_snapshots SET session_json = ?1",
                [raw.as_slice()],
            )
            .unwrap();
        let reader = HistoryStore::open_read_only(&path, QueryControl::default()).unwrap();
        let mut visited = 0;
        reader
            .stream_category_snapshots(|snapshot| {
                visited += 1;
                assert!(snapshot.category_totals.is_empty());
                assert_eq!(snapshot.harness, Some(codex_provider_id()));
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, 1);
    }

    #[test]
    fn statusline_token_aggregate_matches_partial_edges_and_interior_buckets() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let store = HistoryStore::open(&path).unwrap();
        let from = Some(timestamp("2026-01-01T00:30:00Z"));
        let to = Some(timestamp("2026-01-01T03:30:00Z"));
        let mut expected = BTreeMap::new();
        for (index, provider) in [codex_provider_id(), claude_code_provider_id()]
            .into_iter()
            .enumerate()
        {
            let mut fixture = session(&format!("aggregate-{index}"), 100);
            fixture.harness = provider.clone();
            fixture.storage_id = crate::model::storage_id_for_session(&provider, &fixture.id);
            let template = fixture.tokens_history[0].clone();
            fixture.tokens_history = [20, 40, 75, 140, 200, 220]
                .into_iter()
                .enumerate()
                .map(|(n, minute)| {
                    let mut point = template.clone();
                    point.timestamp =
                        timestamp("2026-01-01T00:00:00Z") + chrono::Duration::minutes(minute);
                    point.model = Some(
                        if n % 2 == 0 {
                            "gpt-test"
                        } else {
                            "other-model"
                        }
                        .to_owned(),
                    );
                    point.service_tier = (n % 2 == 0).then(|| "fast".to_owned());
                    point.delta = totals(100 + n as u64);
                    point
                })
                .collect();
            expected.insert(
                provider.to_string(),
                fixture.range_totals_multi(&[(from, to)]).remove(0),
            );
            store
                .observe(Path::new(&format!("aggregate-{index}.jsonl")), &fixture, 1)
                .unwrap();
        }
        let actual = HistoryStore::open_read_only(&path, QueryControl::default())
            .unwrap()
            .token_totals_by_provider(from, to)
            .unwrap();
        for (provider, expected) in expected {
            assert_eq!(actual[&provider].tokens, expected.tokens);
            let encode = |buckets: &[TierBucket]| {
                let mut rows = buckets
                    .iter()
                    .map(|b| {
                        (
                            b.model.clone(),
                            b.service_tier.clone(),
                            serde_json::to_string(&b.tokens).unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                rows.sort();
                rows
            };
            assert_eq!(
                encode(&actual[&provider].buckets),
                encode(&expected.buckets)
            );
        }
    }

    #[test]
    fn statusline_queries_seek_existing_time_indexes() {
        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        let connection = store.open_reader().unwrap();
        let mut explain = connection
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {TOKEN_TOTALS_BY_PROVIDER_SQL}"
            ))
            .unwrap();
        let plan: Vec<String> = explain
            .query_map(params![1, 2, 3, 4, 5, 6], |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|line| line
                .contains("SEARCH r USING INDEX rollup_token_totals_key_idx")
                && line.contains("hour_bucket>?")
                && line.contains("hour_bucket<?")),
            "{plan:?}"
        );
        assert_eq!(
            plan.iter()
                .filter(|line| line
                    .contains("SEARCH r USING INDEX durable_token_events_session_timestamp_idx")
                    && line.contains("timestamp_ms>?")
                    && line.contains("timestamp_ms<?"))
                .count(),
            2,
            "both edges must seek their time range: {plan:?}"
        );
        assert!(
            !plan.iter().any(|line| line.starts_with("SCAN r")),
            "must not scan historical fact tables: {plan:?}"
        );
    }

    #[test]
    #[ignore = "synthetic statusline timing probe; run with --release --ignored --nocapture"]
    fn benchmark_statusline_cold_and_warm_large_ledger() {
        const SESSIONS: u64 = 10_000;
        const HOURS: u64 = 48;
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let writer = HistoryStore::open(&path).unwrap();
        let base = timestamp("2026-01-01T00:00:00Z");
        {
            let mut connection = writer.connection().unwrap();
            let transaction = connection.transaction().unwrap();
            transaction.execute_batch("CREATE TEMP TABLE benchmark_sessions(n INTEGER PRIMARY KEY);
                INSERT INTO benchmark_sessions WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<10000) SELECT x FROM n;
                CREATE TEMP TABLE benchmark_hours(n INTEGER PRIMARY KEY);
                INSERT INTO benchmark_hours WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<47) SELECT x FROM n;
                INSERT INTO durable_sessions(session_key,identity_key,first_event_fingerprint,fingerprint_is_final,current_snapshot_version,created_at_ms,last_seen_at_ms)
                  SELECT 'codex:benchmark-'||n, 'codex:benchmark-'||n, 'synthetic-'||n, 1, 1, 0, 0 FROM benchmark_sessions;
                INSERT INTO session_snapshots(session_key,version,format_version,snapshot_hash,captured_at_ms,session_json)
                  SELECT session_key,1,1,'invalid-by-design',0,X'ff' FROM durable_sessions;").unwrap();
            transaction.execute("INSERT INTO durable_token_events(session_key,event_key,event_index,timestamp_ms,model,service_tier,cumulative_total_tokens,input_tokens,cached_input_tokens,cache_creation_input_tokens,output_tokens,reasoning_output_tokens,total_tokens)
                SELECT d.session_key,'event-'||h.n,h.n,?1+h.n*3600000+1800000,'gpt-test','',(h.n+1)*150,100,25,6,50,12,150 FROM durable_sessions d CROSS JOIN benchmark_hours h", [base.timestamp_millis()]).unwrap();
            transaction.execute_batch("INSERT INTO rollup_token_totals(session_key,hour_bucket,model,service_tier,input_tokens,cached_input_tokens,cache_creation_input_tokens,output_tokens,reasoning_output_tokens,total_tokens)
                SELECT session_key,timestamp_ms/3600000,model,service_tier,input_tokens,cached_input_tokens,cache_creation_input_tokens,output_tokens,reasoning_output_tokens,total_tokens FROM durable_token_events;").unwrap();
            transaction.commit().unwrap();
        }
        drop(writer);
        let from = Some(base + chrono::Duration::hours(24) + chrono::Duration::minutes(15));
        let to = Some(base + chrono::Duration::hours(27) + chrono::Duration::minutes(45));
        let query = || {
            let started = Instant::now();
            let reader = HistoryStore::open_read_only(
                &path,
                QueryControl::with_timeout(Duration::from_millis(250)),
            )
            .unwrap();
            assert_eq!(reader.session_count().unwrap(), SESSIONS);
            let ranges = reader.token_totals_by_provider(from, to).unwrap();
            assert_eq!(ranges["codex"].tokens.total_tokens, SESSIONS * 4 * 150);
            reader.check_query().unwrap();
            started.elapsed()
        };
        // Cold means a newly opened SQLite connection. This deliberately does
        // not claim to evict the OS page cache (the fixture was just written).
        let cold = query();
        let warm: Vec<Duration> = (0..5).map(|_| query()).collect();
        let warm_mean = warm.iter().sum::<Duration>() / warm.len() as u32;
        let warm_max = warm.iter().max().unwrap();
        eprintln!("synthetic statusline: sessions={SESSIONS}, historical_token_rows={}, queried_hours=4, cold_connection={cold:?}, warm_mean={warm_mean:?}, warm_max={warm_max:?}, deadline=250ms, snapshot_parses=0", SESSIONS * HOURS);
    }

    include!("history_integrity_tests.rs");

    fn timestamp(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    fn totals(input: u64) -> TokenTotals {
        TokenTotals {
            input_tokens: input,
            cached_input_tokens: input / 4,
            cache_creation_input_tokens: input / 16,
            output_tokens: input / 2,
            reasoning_output_tokens: input / 8,
            total_tokens: input + input / 2,
            ..Default::default()
        }
    }

    fn session(id: &str, first_input: u64) -> Session {
        let first = TokenHistoryPoint {
            timestamp: timestamp("2026-01-01T00:00:01Z"),
            model: Some("gpt-test".into()),
            service_tier: None,
            request_input_tokens: Some(first_input),
            total_tokens: totals(first_input).total_tokens,
            delta: totals(first_input),
        };
        Session {
            id: id.into(),
            storage_id: crate::model::storage_id_for_session(&codex_provider_id(), id),
            harness: codex_provider_id(),
            thread_name: Some("Test".into()),
            forked_from_id: None,
            parent_thread_id: None,
            agent_path: None,
            agent_nickname: None,
            file_path: "ignored-by-history-store.jsonl".into(),
            gemini_source: None,
            source_availability: SourceAvailability::Present,
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: false,
            started_at: timestamp("2026-01-01T00:00:00Z"),
            last_event_at: first.timestamp,
            working_directory: None,
            originator: None,
            source: None,
            subagent_id_is_path_fallback: false,
            history_mode: None,
            memory_mode: None,
            cli_version: None,
            model_provider: None,
            model: Some("gpt-test".into()),
            service_tier: None,
            plan_type: None,
            credits_unlimited: None,
            credits_balance: None,
            context_window: None,
            latest_context_tokens: None,
            total_turns: 0,
            first_user_message: None,
            tokens_total: first.delta.clone(),
            tokens_by_model: HashMap::new(),
            claude_worktree_history: None,
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
            tokens_history: vec![first],
            rate_limits_history: Vec::<RateLimitSnapshotPoint>::new(),
            turns: Vec::<TurnInfo>::new(),
            tool_catalog: Default::default(),
            tool_observations: Vec::<ToolObservation>::new(),
            tool_metrics: ToolMetrics::default(),
            tool_metrics_by_model: BTreeMap::new(),
            category_totals: BTreeMap::<crate::model::TaskCategory, CategoryMetric>::new(),
            optimization_findings: Vec::<OptimizationFinding>::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        }
    }

    fn store() -> (tempfile::TempDir, HistoryStore) {
        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        (directory, store)
    }

    #[test]
    fn retention_summary_sql_migration_matches_rust_projection_without_full_payload() {
        let (directory, store) = store();
        let path = directory.path().join("source.jsonl");
        let mut original = session("summary-migration", 160);
        original.first_user_message = Some("λ".repeat(5000));
        original.optimization_findings = vec![OptimizationFinding {
            rule_id: "repeat".into(),
            severity: "warning".into(),
            avoidable_calls: 7,
            ..OptimizationFinding::default()
        }];
        original.tokens_history[0].delta.cache_creation_input_tokens = 13;
        original.tokens_history[0].service_tier = Some("fast".into());
        let observed = store.observe(&path, &original, 1).unwrap();
        let expected = serde_json::to_value(&store.session_summaries().unwrap()[0]).unwrap();
        store.mark_path_missing(&path).unwrap();
        let database = store.path.clone();
        drop(store);
        let connection = Connection::open(&database).unwrap();
        connection.execute_batch("DROP TABLE session_summaries; DROP TABLE purged_sessions; ALTER TABLE durable_sessions DROP COLUMN lifecycle; DROP TABLE offline_cases; DROP TABLE offline_experiments; DROP TABLE workflow_finding_lifecycle; DROP TABLE curated_cases; DROP TABLE curated_changes; PRAGMA user_version=10;").unwrap();
        drop(connection);
        let reopened = HistoryStore::open(&database).unwrap();
        let summaries = reopened.session_summaries().unwrap();
        let mut migrated = serde_json::to_value(&summaries[0]).unwrap();
        migrated.as_object_mut().unwrap().remove("lifecycle");
        migrated["source_availability"] = serde_json::json!("present");
        assert_eq!(migrated, expected);
        assert_eq!(summaries[0].lifecycle, SessionLifecycle::Retained);
        assert_eq!(
            summaries[0]
                .first_user_message
                .as_ref()
                .unwrap()
                .chars()
                .count(),
            1024
        );
        assert!(!migrated.as_object().unwrap().contains_key("tokens_history"));
        assert_eq!(
            reopened
                .load_one(&observed.key)
                .unwrap()
                .session
                .first_user_message
                .unwrap()
                .chars()
                .count(),
            5000
        );
        assert!(reopened.has_complete_coverage().unwrap());
    }

    #[test]
    fn retention_purge_is_atomic_excludes_reimports_and_preserves_source_files() {
        let (directory, store) = store();
        let path = directory.path().join("source.jsonl");
        std::fs::write(&path, b"synthetic source left intact").unwrap();
        let original = session("purge", 100);
        let observed = store.observe(&path, &original, 1).unwrap();
        store
            .set_retention_policy(&RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        assert_eq!(store.preview_purge(now).unwrap().sessions, 0);
        store
            .purge_retained(&store.preview_purge(now).unwrap(), now)
            .unwrap();
        assert!(store.has_complete_coverage().unwrap());
        store.mark_path_missing(&path).unwrap();
        let preview = store.preview_purge(now).unwrap();
        assert_eq!(preview.sessions, 1);
        assert_eq!(preview.sample_sessions.len(), 1);
        assert!(!preview.sample_sessions[0].title.is_empty());
        assert!(!preview.sample_sessions[0].harness.is_empty());
        assert_eq!(
            preview.sample_sessions[0].total_tokens,
            original.tokens_total.total_tokens
        );
        let purged = store.purge_retained(&preview, now).unwrap();
        assert_eq!(purged.removed_keys, vec![observed.key.clone()]);
        assert!(!store.has_complete_coverage().unwrap());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"synthetic source left intact"
        );
        assert!(store.session_keys().unwrap().is_empty());
        assert!(store.session_summaries().unwrap().is_empty());
        assert!(store.load_one(&observed.key).is_err());
        assert!(store
            .observe(&directory.path().join("copy.jsonl"), &original, 2)
            .unwrap_err()
            .is::<PurgedSource>());
        assert!(store.purge_retained(&preview, now).is_err());
        assert_eq!(store.retention_status().unwrap().purged_sessions, 1);
        let database = store.path.clone();
        drop(store);
        let reopened = HistoryStore::open(&database).unwrap();
        assert!(reopened.is_session_excluded(&original).unwrap());
        assert!(!reopened.has_complete_coverage().unwrap());
        let mut different = original;
        different.started_at += chrono::Duration::days(1);
        assert!(reopened.observe(&path, &different, 3).is_ok());
    }

    #[test]
    fn purged_accounting_is_complete_only_after_trusted_event_bound() {
        let (directory, store) = store();
        let path = directory.path().join("lost.jsonl");
        let mut lost = session("lost-accounting", 100);
        // A later token event than the summary endpoint must still bound the
        // lost window. The budget reads events, not just session summaries.
        lost.tokens_history[0].timestamp = timestamp("2026-09-01T12:34:56Z");
        store.observe(&path, &lost, 1).unwrap();
        store.mark_path_missing(&path).unwrap();
        store
            .set_retention_policy(&RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        store
            .purge_retained(&store.preview_purge(now).unwrap(), now)
            .unwrap();
        assert!(!store.has_complete_coverage().unwrap());
        assert!(store
            .accounting_coverage_since(timestamp("2026-09-01T12:34:56Z").timestamp_millis())
            .unwrap()
            .is_none());
        assert!(store
            .accounting_coverage_since(timestamp("2026-10-01T00:00:00Z").timestamp_millis())
            .unwrap()
            .is_some());
        let database = store.path.clone();
        drop(store);
        let reopened = HistoryStore::open(&database).unwrap();
        assert!(reopened
            .accounting_coverage_since(timestamp("2026-10-01T00:00:00Z").timestamp_millis())
            .unwrap()
            .is_some());
        let bound: i64 = reopened
            .connection()
            .unwrap()
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM history_meta WHERE key='accounting_loss_bound_ms'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(reopened.accounting_coverage_since(bound).unwrap().is_none());
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap()
            .is_some());
        let mut earlier = session("earlier-loss", 100);
        earlier.tokens_history[0].timestamp = timestamp("2026-08-01T00:00:00Z");
        let earlier_path = directory.path().join("earlier.jsonl");
        reopened.observe(&earlier_path, &earlier, 2).unwrap();
        reopened.mark_path_missing(&earlier_path).unwrap();
        reopened
            .purge_retained(&reopened.preview_purge(now).unwrap(), now)
            .unwrap();
        let (next_bound, count, revision): (i64, i64, i64) = reopened
            .connection()
            .unwrap()
            .query_row(
                "SELECT
                   (SELECT CAST(value AS INTEGER) FROM history_meta WHERE key='accounting_loss_bound_ms'),
                   (SELECT CAST(value AS INTEGER) FROM history_meta WHERE key='accounting_loss_tombstone_count'),
                   (SELECT CAST(value AS INTEGER) FROM history_meta WHERE key='accounting_loss_revision')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((next_bound, count, revision), (bound, 2, 2));
        let marker = database.with_file_name("history.sqlite3.recovery.json");
        std::fs::write(&marker, b"{}").unwrap();
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap_or(None)
            .is_none());
        std::fs::remove_file(&marker).unwrap();
        let connection = reopened.connection().unwrap();
        connection
            .execute(
                "UPDATE history_meta SET value='999' WHERE key='accounting_loss_tombstone_count'",
                [],
            )
            .unwrap();
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap()
            .is_none());
        connection
            .execute(
                "UPDATE history_meta SET value='2' WHERE key='accounting_loss_tombstone_count'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE history_meta SET value='bad' WHERE key='accounting_loss_revision'",
                [],
            )
            .unwrap();
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap()
            .is_none());
        connection
            .execute(
                "UPDATE history_meta SET value='2' WHERE key='accounting_loss_revision'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE history_meta SET value='bad' WHERE key='accounting_loss_bound_ms'",
                [],
            )
            .unwrap();
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap()
            .is_none());
        connection
            .execute(
                "DELETE FROM history_meta WHERE key='accounting_loss_bound_ms'",
                [],
            )
            .unwrap();
        assert!(reopened
            .accounting_coverage_since(timestamp("2026-10-01T00:00:00Z").timestamp_millis())
            .unwrap()
            .is_none());
        drop(connection);
        let late_path = directory.path().join("late.jsonl");
        reopened
            .observe(&late_path, &session("later-legacy-loss", 100), 3)
            .unwrap();
        reopened.mark_path_missing(&late_path).unwrap();
        reopened
            .purge_retained(&reopened.preview_purge(now).unwrap(), now)
            .unwrap();
        assert!(reopened
            .accounting_coverage_since(bound + 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn retention_purge_preview_rejects_a_resumed_present_source() {
        let (directory, store) = store();
        let path = directory.path().join("source.jsonl");
        let original = session("resume-before-confirm", 100);
        store.observe(&path, &original, 1).unwrap();
        store.mark_path_missing(&path).unwrap();
        store
            .set_retention_policy(&RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        let preview = store.preview_purge(now).unwrap();
        store.observe(&path, &original, 2).unwrap();
        assert!(store.purge_retained(&preview, now).is_err());
        assert_eq!(store.stats().unwrap().sessions, 1);
        assert_eq!(store.retention_status().unwrap().purged_sessions, 0);
    }

    #[test]
    fn retention_purge_rejects_a_cutoff_newer_than_active_policy() {
        let (directory, store) = store();
        let path = directory.path().join("tampered-cutoff.jsonl");
        store
            .observe(&path, &session("tampered-cutoff", 100), 1)
            .unwrap();
        store.mark_path_missing(&path).unwrap();
        store
            .set_retention_policy(&RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        let mut preview = store.preview_purge(now).unwrap();
        assert_eq!(preview.sessions, 1);
        // All candidates are unchanged, so the candidate hash alone cannot
        // validate the policy boundary supplied by an IPC caller.
        preview.cutoff_utc_day = "2026-10-05".into();
        assert!(store
            .purge_retained(&preview, now)
            .unwrap_err()
            .to_string()
            .contains("cutoff exceeds"));
        assert_eq!(store.retention_status().unwrap().retained_sessions, 1);
        assert_eq!(store.retention_status().unwrap().purged_sessions, 0);
        assert!(!directory
            .path()
            .join("history.sqlite3.exclusions.jsonl")
            .exists());
        preview.cutoff_utc_day = "2026-9-01".into();
        assert!(store
            .purge_retained(&preview, now)
            .unwrap_err()
            .to_string()
            .contains("invalid purge cutoff"));
        assert_eq!(store.retention_status().unwrap().retained_sessions, 1);
        store
            .purge_retained(&store.preview_purge(now).unwrap(), now)
            .unwrap();
        assert_eq!(store.retention_status().unwrap().purged_sessions, 1);
    }

    #[test]
    fn retention_policy_changes_invalidate_preview_even_when_original_policy_is_restored() {
        let (directory, store) = store();
        let path = directory.path().join("policy.jsonl");
        store
            .observe(&path, &session("stale-policy", 100), 1)
            .unwrap();
        store.mark_path_missing(&path).unwrap();
        let days30 = RetentionPolicy {
            retained_days: Some(30),
        };
        store.set_retention_policy(&days30).unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        let preview = store.preview_purge(now).unwrap();
        assert_eq!(preview.sessions, 1);
        store
            .set_retention_policy(&RetentionPolicy::default())
            .unwrap();
        assert!(store
            .purge_retained(&preview, now)
            .unwrap_err()
            .to_string()
            .contains("policy changed"));
        assert_eq!(store.retention_status().unwrap().retained_sessions, 1);
        assert_eq!(store.retention_status().unwrap().purged_sessions, 0);
        store.set_retention_policy(&days30).unwrap();
        assert!(store.purge_retained(&preview, now).is_err());
        let fresh = store.preview_purge(now).unwrap();
        assert!(fresh.policy_revision > preview.policy_revision);
        store.purge_retained(&fresh, now).unwrap();
        assert_eq!(store.retention_status().unwrap().purged_sessions, 1);
    }

    #[test]
    fn retention_recovery_preserves_corrupt_database_and_committed_exclusions() {
        let (directory, store) = store();
        let path = directory.path().join("source.jsonl");
        let original = session("erased-before-corruption", 100);
        store.observe(&path, &original, 1).unwrap();
        store.mark_path_missing(&path).unwrap();
        store
            .set_retention_policy(&RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let now = timestamp("2026-10-04T12:00:00Z");
        store
            .purge_retained(&store.preview_purge(now).unwrap(), now)
            .unwrap();
        let database = store.path.clone();
        drop(store);
        std::fs::write(&database, b"synthetic damaged database").unwrap();
        std::fs::write(
            database.with_file_name("history.sqlite3-wal"),
            b"synthetic wal",
        )
        .unwrap();
        std::fs::write(
            database.with_file_name("history.sqlite3-shm"),
            b"synthetic shm",
        )
        .unwrap();
        let (replacement, receipt) = HistoryStore::recover_unavailable(&database).unwrap();
        assert_eq!(
            std::fs::read(receipt.backup_directory.join("history.sqlite3")).unwrap(),
            b"synthetic damaged database"
        );
        assert_eq!(
            std::fs::read(receipt.backup_directory.join("history.sqlite3-wal")).unwrap(),
            b"synthetic wal"
        );
        assert_eq!(
            std::fs::read(receipt.backup_directory.join("history.sqlite3-shm")).unwrap(),
            b"synthetic shm"
        );
        assert!(!replacement.has_complete_coverage().unwrap());
        assert!(replacement.is_session_excluded(&original).unwrap());
        assert!(replacement
            .observe(&path, &original, 2)
            .unwrap_err()
            .is::<PurgedSource>());
        drop(replacement);
        let reopened = HistoryStore::open(&database).unwrap();
        assert!(!reopened.has_complete_coverage().unwrap());
        assert_eq!(reopened.retention_status().unwrap().purged_sessions, 1);
    }

    #[test]
    fn retention_confirmed_exclusion_survives_sql_rollback_then_corrupt_recovery() {
        let (directory, store) = store();
        let original = session("confirmed-before-commit-failure", 100);
        let key = store
            .observe(&directory.path().join("source.jsonl"), &original, 1)
            .unwrap()
            .key;
        // Simulate failure after durable confirmed intent but before SQL commit.
        let intent = vec![(
            key.clone(),
            provider_identity(&original).unwrap(),
            first_event_fingerprint(&original),
        )];
        lifecycle::write_exclusions(&store.path, &intent, now_ms()).unwrap();
        let database = store.path.clone();
        drop(store);
        let reopened = HistoryStore::open(&database).unwrap();
        assert!(reopened.has_session_key(&key).unwrap());
        assert!(!reopened.is_session_excluded(&original).unwrap());
        drop(reopened);
        std::fs::write(&database, b"synthetic damage after commit failure").unwrap();
        let (replacement, _) = HistoryStore::recover_unavailable(&database).unwrap();
        assert!(replacement.is_session_excluded(&original).unwrap());
        assert!(!replacement.has_complete_coverage().unwrap());
    }

    #[test]
    fn retention_recovery_marker_cannot_claim_complete_after_interrupted_replacement() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("history.sqlite3");
        drop(HistoryStore::open(&database).unwrap());
        let receipt = RecoveryReceipt {
            backup_directory: directory.path().join("preserved"),
            recovered_at_ms: now_ms(),
        };
        let marker = database.with_file_name("history.sqlite3.recovery.json");
        std::fs::write(&marker, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let read_only = HistoryStore::open_read_only(&database, QueryControl::default()).unwrap();
        assert!(!read_only.has_complete_coverage().unwrap());
        assert!(!read_only.retention_status().unwrap().coverage_complete);
        // Read-only queries must not repair SQL or remove the evidence.
        assert!(marker.exists());
        assert_eq!(
            Connection::open(&database)
                .unwrap()
                .query_row(
                    "SELECT value FROM history_meta WHERE key='coverage_complete'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "1"
        );
        drop(read_only);
        let store = HistoryStore::open(&database).unwrap();
        assert!(!store.has_complete_coverage().unwrap());
        assert_eq!(
            store.recovery_receipt().unwrap().unwrap().backup_directory,
            receipt.backup_directory
        );
    }

    #[test]
    fn retention_unverified_exclusion_journal_fails_closed_without_erasing_backup() {
        let (directory, store) = store();
        let database = store.path.clone();
        drop(store);
        std::fs::write(
            database.with_file_name("history.sqlite3.exclusions.jsonl"),
            b"invalid complete record\n",
        )
        .unwrap();
        assert!(HistoryStore::open(&database).is_err());
        assert!(HistoryStore::recover_unavailable(&database).is_err());
        let preserved = std::fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("history-recovery-")
            })
            .unwrap();
        assert!(preserved.path().join("history.sqlite3").is_file());
    }

    #[test]
    fn retention_exclusion_cache_survives_unavailable_ledger_and_rejects_invalid_journal() {
        let (directory, store) = store();
        let original = session("purged-unavailable", 100);
        let database = store.path.clone();
        let intent = vec![(
            "codex:thread:purged-unavailable".into(),
            provider_identity(&original).unwrap(),
            first_event_fingerprint(&original),
        )];
        lifecycle::write_exclusions(&database, &intent, now_ms()).unwrap();
        drop(store);
        std::fs::write(&database, b"synthetic corruption").unwrap();
        assert!(HistoryStore::open(&database).is_err());
        let mut cache = ExclusionCache::at(database.clone());
        let mut copy = original.clone();
        copy.file_path = directory
            .path()
            .join("resumed-copy.jsonl")
            .to_string_lossy()
            .into_owned();
        copy.tokens_total.input_tokens += 100;
        assert!(cache.is_excluded(&copy).unwrap());
        let fresh = session("never-purged", 10);
        assert!(!cache.is_excluded(&fresh).unwrap());
        let journal = database.with_file_name("history.sqlite3.exclusions.jsonl");
        std::fs::write(&journal, b"invalid completed record\n").unwrap();
        assert!(cache.is_excluded(&fresh).is_err());
        std::fs::remove_file(&journal).unwrap();
        assert!(cache.is_excluded(&copy).is_err());
    }

    #[test]
    fn retention_complete_coverage_rejects_unverified_exclusions_after_open() {
        let (directory, store) = store();
        assert!(store.has_complete_coverage().unwrap());
        let journal = directory.path().join("history.sqlite3.exclusions.jsonl");
        std::fs::write(&journal, b"invalid complete erasure record\n").unwrap();
        assert!(store.has_complete_coverage().is_err());
        assert!(store.retention_status().is_err());
        std::fs::remove_file(journal).unwrap();
        // Removing previously observed evidence does not make it verified.
        assert!(store.has_complete_coverage().is_err());
    }

    #[test]
    fn retention_journal_repairs_chunked_partial_tail_and_preserves_completed_records() {
        use std::io::Write;
        let (directory, store) = store();
        let original = session("prior-erasure", 100);
        let next = session("next-erasure", 200);
        let identities = |session: &Session| {
            vec![(
                session.effective_storage_id(),
                provider_identity(session).unwrap(),
                first_event_fingerprint(session),
            )]
        };
        lifecycle::write_exclusions(&store.path, &identities(&original), now_ms()).unwrap();
        let journal = directory.path().join("history.sqlite3.exclusions.jsonl");
        let prior = std::fs::read(&journal).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(&vec![b'x'; 96 * 1024 + 7])
            .unwrap();
        lifecycle::write_exclusions(&store.path, &identities(&next), now_ms()).unwrap();
        assert!(std::fs::read(&journal).unwrap().starts_with(&prior));
        let mut cache = ExclusionCache::at(store.path.clone());
        assert!(cache.is_excluded(&original).unwrap());
        assert!(cache.is_excluded(&next).unwrap());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(&vec![b'x'; 32 * 1024 * 1024 + 1])
            .unwrap();
        assert!(lifecycle::write_exclusions(&store.path, &identities(&next), now_ms()).is_err());
    }

    #[test]
    fn retention_oversized_recovery_marker_fails_without_allocating_or_overwriting_history() {
        let (_directory, store) = store();
        let database = store.path.clone();
        let marker = database.with_file_name("history.sqlite3.recovery.json");
        std::fs::write(marker, vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert!(store
            .recovery_receipt()
            .unwrap_err()
            .to_string()
            .contains("safe size limit"));
        drop(store);
        assert!(HistoryStore::open(&database)
            .err()
            .unwrap()
            .to_string()
            .contains("safe size limit"));
        assert!(database.is_file());
    }

    #[test]
    fn retention_large_summary_listing_is_bounded_and_independent_of_full_snapshot_payloads() {
        let (directory, store) = store();
        for index in 0..256 {
            let mut original = session(&format!("bounded-{index}"), 100);
            original.thread_name = Some("λ".repeat(4096));
            original.first_user_message = Some("λ".repeat(8192));
            let path = directory.path().join(format!("source-{index}.jsonl"));
            store.observe(&path, &original, 1).unwrap();
            store.mark_path_missing(&path).unwrap();
        }
        // A summary read must not deserialize full stored sessions, even when
        // a full payload would fail. The source of its preview is materialized.
        store
            .connection()
            .unwrap()
            .execute("UPDATE session_snapshots SET session_json=x'FF'", [])
            .unwrap();
        let summaries = store.session_summaries().unwrap();
        assert_eq!(summaries.len(), 256);
        for summary in &summaries {
            assert_eq!(summary.lifecycle, SessionLifecycle::Retained);
            assert_eq!(summary.thread_name.as_ref().unwrap().chars().count(), 512);
            assert_eq!(
                summary.first_user_message.as_ref().unwrap().chars().count(),
                1024
            );
        }
        let bytes = serde_json::to_vec(&summaries).unwrap();
        assert!(bytes.len() < 2 * 1024 * 1024);
        assert!(!String::from_utf8(bytes).unwrap().contains("tokens_history"));
        assert!(store.load_one(&summaries[0].storage_id).is_err());
    }

    fn tool(
        at: &str,
        kind: crate::model::ToolKind,
        outcome: ToolOutcome,
        model: Option<&str>,
        turn: Option<&str>,
        target: Option<&str>,
    ) -> ToolObservation {
        tool_with_origin(at, kind, outcome, model, turn, target, ToolOrigin::Core)
    }

    #[allow(clippy::too_many_arguments)]
    fn tool_with_origin(
        at: &str,
        kind: crate::model::ToolKind,
        outcome: ToolOutcome,
        model: Option<&str>,
        turn: Option<&str>,
        target: Option<&str>,
        origin: ToolOrigin,
    ) -> ToolObservation {
        tool_with_dimensions(
            at,
            kind,
            outcome,
            model,
            turn,
            target,
            origin,
            &[],
            None,
            None,
        )
    }

    /// Full-control fixture builder for the issue #44 open-set dimensions:
    /// `providers` (mcp_server, one row per entry), `shell_family`, and
    /// `language`.
    #[allow(clippy::too_many_arguments)]
    fn tool_with_dimensions(
        at: &str,
        kind: crate::model::ToolKind,
        outcome: ToolOutcome,
        model: Option<&str>,
        turn: Option<&str>,
        target: Option<&str>,
        origin: ToolOrigin,
        providers: &[&str],
        shell_family: Option<&str>,
        language: Option<&str>,
    ) -> ToolObservation {
        ToolObservation {
            call_id: format!("call-{at}"),
            turn_id: turn.map(Into::into),
            harness: codex_provider_id(),
            model: model.map(Into::into),
            timestamp: timestamp(at),
            kind,
            name: "tool".into(),
            namespace: None,
            providers: providers.iter().map(|value| (*value).to_owned()).collect(),
            effective_tools: Vec::new(),
            target: target.map(Into::into),
            resource_id: None,
            origin,
            shell_family: shell_family.map(str::to_owned),
            language: language.map(str::to_owned),
            outcome,
            duration_ms: Some(40),
            output_bytes: 128,
        }
    }

    /// Adversarial rollup fixture: multiple models and tiers, a model-less
    /// event, mutation-target repeats that straddle window boundaries (so
    /// retry/one-shot counts differ per window), and dated plus undated
    /// findings.
    fn rich_session(id: &str) -> Session {
        use crate::model::ToolKind;
        let mut fixture = session(id, 100);
        let event =
            |at: &str, model: Option<&str>, tier: Option<&str>, input: u64| TokenHistoryPoint {
                timestamp: timestamp(at),
                model: model.map(Into::into),
                service_tier: tier.map(Into::into),
                request_input_tokens: Some(input),
                total_tokens: 0,
                delta: totals(input),
            };
        fixture.tokens_history = vec![
            event("2026-01-01T00:00:01Z", Some("gpt-a"), None, 100),
            event("2026-01-01T06:00:00Z", Some("gpt-a"), Some("fast"), 40),
            // Sub-millisecond precision at an exact window bound: both paths
            // must classify it identically (comparisons are ms-floored).
            event("2026-01-01T12:00:00.000441Z", Some("gpt-b"), None, 70),
            event("2026-01-01T18:00:00Z", None, None, 30),
            event("2026-01-02T00:00:00Z", Some("gpt-b"), Some("fast"), 55),
            event("2026-01-02T09:30:00Z", Some("gpt-a"), None, 20),
        ];
        fixture.tool_observations = vec![
            tool(
                "2026-01-01T01:00:00Z",
                ToolKind::Read,
                ToolOutcome::Success,
                Some("gpt-a"),
                Some("t1"),
                None,
            ),
            tool(
                "2026-01-01T05:00:00Z",
                ToolKind::Mutation,
                ToolOutcome::Success,
                Some("gpt-a"),
                Some("t1"),
                Some("hash-x"),
            ),
            // Same (turn, target) mutated again the next day: a retry when the
            // window spans both days, two one-shots when windows split them.
            tool(
                "2026-01-02T05:00:00Z",
                ToolKind::Mutation,
                ToolOutcome::Failure,
                Some("gpt-b"),
                Some("t1"),
                Some("hash-x"),
            ),
            tool(
                "2026-01-02T06:00:00Z",
                ToolKind::Command,
                ToolOutcome::Unknown,
                None,
                None,
                None,
            ),
            tool(
                "2026-01-02T07:00:00Z",
                ToolKind::Search,
                ToolOutcome::Pending,
                Some("gpt-b"),
                Some("t2"),
                None,
            ),
        ];
        fixture.optimization_findings = vec![
            OptimizationFinding {
                rule_id: "rule-a".into(),
                severity: "warning".into(),
                avoidable_calls: 3,
                timestamp: Some(timestamp("2026-01-01T13:00:00Z")),
                ..OptimizationFinding::default()
            },
            OptimizationFinding {
                rule_id: "rule-b".into(),
                severity: "info".into(),
                avoidable_calls: 1,
                timestamp: Some(timestamp("2026-01-02T08:00:00Z")),
                ..OptimizationFinding::default()
            },
            OptimizationFinding {
                rule_id: "rule-c".into(),
                severity: "warning".into(),
                avoidable_calls: 0,
                timestamp: None,
                ..OptimizationFinding::default()
            },
        ];
        fixture.last_event_at = timestamp("2026-01-02T09:30:00Z");
        fixture
    }

    #[test]
    fn period_comparison_counts_only_proven_usage_bearing_model_calls() {
        let (_directory, store) = store();
        let mut claude = session("claude-period-calls", 100);
        claude.harness = crate::provider::claude_code_provider_id();
        claude.storage_id = crate::model::storage_id_for_session(&claude.harness, &claude.id);
        append_event(&mut claude, 200, "2026-01-01T01:00:00Z");
        append_event(&mut claude, 300, "2026-01-01T02:00:00Z");
        claude.tokens_history[2].request_input_tokens = None;
        let codex = session("codex-period-calls", 100);
        let generation = store.begin_scan().unwrap().max(1);
        let claude_key = store
            .observe(Path::new("claude-period-calls.jsonl"), &claude, generation)
            .unwrap()
            .key;
        let codex_key = store
            .observe(Path::new("codex-period-calls.jsonl"), &codex, generation)
            .unwrap()
            .key;
        let windows = [
            (
                Some(timestamp("2026-01-01T00:00:01Z")),
                Some(timestamp("2026-01-01T01:00:00Z")),
            ),
            (
                Some(timestamp("2026-01-01T01:00:00Z")),
                Some(timestamp("2026-01-01T02:00:00Z")),
            ),
        ];
        let keys = [claude_key.clone(), codex_key.clone()];
        let result = store
            .range_totals_with_recorded_model_calls(&keys, &keys, &windows)
            .unwrap();
        assert_eq!(result[0][&claude_key].recorded_model_calls, Some(2));
        assert_eq!(result[1][&claude_key].recorded_model_calls, None);
        assert_eq!(result[0][&codex_key].recorded_model_calls, None);
        let ordinary = store.range_totals_multi(&keys, &windows).unwrap();
        assert_eq!(ordinary[0][&claude_key].recorded_model_calls, None);
        assert_eq!(
            ordinary[0][&claude_key].tokens,
            result[0][&claude_key].tokens
        );
        assert_eq!(
            ordinary[1][&claude_key].tokens,
            result[1][&claude_key].tokens
        );
    }

    #[test]
    fn ledger_range_totals_match_in_memory_rollups() {
        let (_directory, store) = store();
        let sessions = [rich_session("golden-a"), rich_session("golden-b")];
        let generation = store.begin_scan().unwrap().max(1);
        let mut keys = Vec::new();
        for (index, fixture) in sessions.iter().enumerate() {
            let stored = store
                .observe(
                    Path::new(&format!("golden-{index}.jsonl")),
                    fixture,
                    generation,
                )
                .unwrap();
            keys.push(stored.key);
        }

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            (None, None),
            // Exactly the first day; the upper bound hits an event timestamp.
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-02T00:00:00Z")),
            // Second day only: splits the repeated mutation target.
            (bound("2026-01-02T00:00:01Z"), None),
            // Open start.
            (None, bound("2026-01-01T11:59:59Z")),
            // Empty window.
            (bound("2027-01-01T00:00:00Z"), bound("2027-06-01T00:00:00Z")),
            // Single instant equal to an event timestamp.
            (bound("2026-01-01T12:00:00Z"), bound("2026-01-01T12:00:00Z")),
        ];

        let from_ledger = store.range_totals_multi(&keys, &windows).unwrap();
        for (window_index, window) in windows.iter().enumerate() {
            for (fixture, key) in sessions.iter().zip(&keys) {
                let expected = fixture.range_totals_multi(std::slice::from_ref(window));
                let expected = &expected[0];
                match from_ledger[window_index].get(key) {
                    Some(actual) => {
                        assert_eq!(
                            &actual.tokens, &expected.tokens,
                            "tokens window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.buckets, &expected.buckets,
                            "buckets window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.tool_metrics, &expected.tool_metrics,
                            "tool_metrics window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.tool_metrics_by_model, &expected.tool_metrics_by_model,
                            "tool_metrics_by_model window {window_index} {key}"
                        );
                        assert_eq!(
                            actual.optimization_findings_count,
                            expected.optimization_findings_count,
                            "findings count window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.optimization_summary, &expected.optimization_summary,
                            "findings summary window {window_index} {key}"
                        );
                    }
                    None => {
                        assert!(
                            !crate::commands::range_has_data(expected),
                            "ledger omitted a window with data: window {window_index} {key}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bulk_scan_deferred_rollups_rebuild_matches_in_memory_oracle() {
        // Issue #132: `observe_bulk` writes facts but skips the per-session
        // rollup upserts `observe` performs. This is the golden-equality
        // proof that deferring is a performance shortcut and never a
        // correctness one: after `rebuild_rollups`, the ledger must match
        // exactly the same in-memory oracle
        // `ledger_range_totals_match_in_memory_rollups` compares against.
        let (_directory, store) = store();
        let sessions = [rich_session("bulk-a"), rich_session("bulk-b")];
        let generation = store.begin_scan().unwrap().max(1);
        let mut keys = Vec::new();
        for (index, fixture) in sessions.iter().enumerate() {
            let outcome = store
                .observe_bulk(
                    Path::new(&format!("bulk-{index}.jsonl")),
                    fixture,
                    generation,
                )
                .unwrap();
            assert!(
                outcome.rollups_deferred,
                "a brand new session's facts changed, so rollups must have been deferred"
            );
            keys.push(outcome.stored.key);
        }

        // Before the rebuild, rollups are genuinely absent for these
        // sessions — not merely stale — proving `observe_bulk` actually
        // skipped the upserts rather than just reporting a misleading flag,
        // while the facts themselves are already durable.
        {
            let connection = store.connection().unwrap();
            for key in &keys {
                let rollup_rows: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM rollup_token_totals WHERE session_key = ?1",
                        [key.as_str()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    rollup_rows, 0,
                    "rollup_token_totals for {key} must be empty before rebuild"
                );
                let fact_rows: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM durable_token_events WHERE session_key = ?1",
                        [key.as_str()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(
                    fact_rows > 0,
                    "facts for {key} must already be durable before rebuild"
                );
            }
        }
        assert!(store.rollups_are_stale().unwrap());

        assert!(store.rebuild_rollups_if_stale().unwrap());
        assert!(!store.rollups_are_stale().unwrap());
        // A second call is a no-op: nothing deferred since the last rebuild.
        assert!(!store.rebuild_rollups_if_stale().unwrap());

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            (None, None),
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-02T00:00:00Z")),
            (bound("2026-01-02T00:00:01Z"), None),
        ];
        let from_ledger = store.range_totals_multi(&keys, &windows).unwrap();
        for (window_index, window) in windows.iter().enumerate() {
            for (fixture, key) in sessions.iter().zip(&keys) {
                let expected = fixture.range_totals_multi(std::slice::from_ref(window));
                let expected = &expected[0];
                match from_ledger[window_index].get(key) {
                    Some(actual) => {
                        assert_eq!(
                            &actual.tokens, &expected.tokens,
                            "tokens window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.buckets, &expected.buckets,
                            "buckets window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.tool_metrics, &expected.tool_metrics,
                            "tool_metrics window {window_index} {key}"
                        );
                        assert_eq!(
                            &actual.tool_metrics_by_model, &expected.tool_metrics_by_model,
                            "tool_metrics_by_model window {window_index} {key}"
                        );
                    }
                    None => {
                        assert!(
                            !crate::commands::range_has_data(expected),
                            "ledger omitted a window with data: window {window_index} {key}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn observe_bulk_batch_writes_many_sessions_in_one_transaction_matching_oracle() {
        // Issue #132: `observe_bulk_batch` is the actual write-count
        // reduction — one COMMIT for the whole batch instead of one per
        // session. Proves it produces the same materialized sessions and
        // (after rebuild) the same ledger totals as one-session-at-a-time
        // `observe_bulk`, and that the batch really did share one
        // transaction (only one `source_locations` write per row regardless
        // of batch size is implicit; here we check the observable output).
        let (_directory, store) = store();
        let sessions = [
            rich_session("batch-a"),
            rich_session("batch-b"),
            rich_session("batch-c"),
        ];
        let generation = store.begin_scan().unwrap().max(1);
        let paths: Vec<PathBuf> = (0..sessions.len())
            .map(|index| PathBuf::from(format!("batch-{index}.jsonl")))
            .collect();
        let items: Vec<(&Path, &Session, i64)> = paths
            .iter()
            .zip(&sessions)
            .map(|(path, session)| (path.as_path(), session, generation))
            .collect();

        let outcomes = store.observe_bulk_batch(&items).unwrap();
        assert_eq!(outcomes.len(), sessions.len());
        for outcome in &outcomes {
            assert!(outcome.rollups_deferred);
        }
        assert!(store.rollups_are_stale().unwrap());
        assert!(store.rebuild_rollups_if_stale().unwrap());

        let keys: Vec<String> = outcomes.iter().map(|o| o.stored.key.clone()).collect();
        let windows: Vec<RangeWindow> = vec![(None, None)];
        let from_ledger = store.range_totals_multi(&keys, &windows).unwrap();
        for (fixture, key) in sessions.iter().zip(&keys) {
            let expected = fixture.range_totals_multi(&windows);
            let actual = from_ledger[0]
                .get(key)
                .expect("batch-written session must be queryable after rebuild");
            assert_eq!(&actual.tokens, &expected[0].tokens);
            assert_eq!(&actual.tool_metrics, &expected[0].tool_metrics);
        }
    }

    #[test]
    fn observe_bulk_batch_rolls_back_the_whole_batch_on_one_bad_item() {
        // Documents and locks in `observe_bulk_batch`'s failure contract: one
        // item's error must not leave the rest of the batch half-written,
        // because the caller's fallback (`AppState::reconcile_scanned_batch_if_current`
        // retrying the batch one session at a time via `observe_bulk`)
        // depends on nothing from the failed attempt being durable.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let good = rich_session("good");
        let mut bad = rich_session("bad");
        bad.id = String::new(); // `provider_identity` rejects an empty id.
        let good_path = PathBuf::from("good.jsonl");
        let bad_path = PathBuf::from("bad.jsonl");
        let items: Vec<(&Path, &Session, i64)> = vec![
            (good_path.as_path(), &good, generation),
            (bad_path.as_path(), &bad, generation),
        ];

        assert!(store.observe_bulk_batch(&items).is_err());

        let connection = store.connection().unwrap();
        let sessions: i64 = connection
            .query_row("SELECT COUNT(*) FROM durable_sessions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            sessions, 0,
            "a failed batch must roll back every item, including ones that individually succeeded"
        );
    }

    #[test]
    fn observe_bulk_batch_read_back_matches_per_key_load_one_including_a_missing_key() {
        // Issue #182 fix 2: `observe_bulk_batch`'s read-back
        // (`HistoryStore::load_batch_outcomes`) now reuses one
        // `open_reader()` connection across every key instead of opening a
        // fresh `Connection` per `load_one` call. This calls the actual
        // extracted read-back helper (not a hand-written stand-in) with a
        // synthetic `written` list, and proves it is behaviorally
        // identical to a loop of the original per-key-fresh-connection
        // `load_one` calls — for both the ordinary case and, crucially, the
        // missing-key case — and that it did NOT quietly adopt
        // `load_many`'s best-effort skip-and-warn semantics (issue #139),
        // which would silently misalign every outcome after a missing key
        // rather than failing the call the way `observe_bulk_batch`'s
        // documented contract requires.
        let (_directory, store) = store();
        let sessions = [
            rich_session("mk-a"),
            rich_session("mk-b"),
            rich_session("mk-c"),
        ];
        let generation = store.begin_scan().unwrap().max(1);
        let paths: Vec<PathBuf> = (0..sessions.len())
            .map(|index| PathBuf::from(format!("mk-{index}.jsonl")))
            .collect();
        let items: Vec<(&Path, &Session, i64)> = paths
            .iter()
            .zip(&sessions)
            .map(|(path, session)| (path.as_path(), session, generation))
            .collect();
        let outcomes = store.observe_bulk_batch(&items).unwrap();
        let keys: Vec<String> = outcomes.iter().map(|o| o.stored.key.clone()).collect();
        // `written` in the shape `load_batch_outcomes` expects: (key,
        // displaced_key, rollups_deferred). None of these sessions collide
        // with an existing storage id, so nothing was displaced.
        let written: Vec<(String, Option<String>, bool)> =
            keys.iter().map(|key| (key.clone(), None, true)).collect();

        // Old path: one fresh reader connection per key, via the
        // public(crate) `load_one` method — exactly what
        // `observe_bulk_batch` did before this fix.
        let old_path: Vec<StoredSession> = keys
            .iter()
            .map(|key| store.load_one(key).unwrap())
            .collect();

        // New path: the actual production read-back helper, which reuses
        // one shared reader connection across every key.
        let new_outcomes = store.load_batch_outcomes(written.clone()).unwrap();
        let new_path: Vec<StoredSession> = new_outcomes
            .into_iter()
            .map(|outcome| outcome.stored)
            .collect();

        assert_eq!(old_path.len(), new_path.len());
        for (old, new) in old_path.iter().zip(&new_path) {
            assert_eq!(old.key, new.key);
            assert_eq!(old.session.storage_id, new.session.storage_id);
            assert_eq!(
                old.session.source_availability,
                new.session.source_availability
            );
            assert_eq!(
                &old.session.tokens_total, &new.session.tokens_total,
                "shared-connection read-back must materialize the same session content"
            );
        }

        // Missing-key case: a key that was never written, spliced in the
        // middle so a length mismatch (rather than a total failure) would
        // still be visible as misalignment.
        let mut keys_with_missing = keys.clone();
        keys_with_missing.insert(1, "does-not-exist".to_string());
        let mut written_with_missing = written.clone();
        written_with_missing.insert(1, ("does-not-exist".to_string(), None, true));

        let old_path_result: Result<Vec<StoredSession>> = keys_with_missing
            .iter()
            .map(|key| store.load_one(key))
            .collect();
        assert!(
            old_path_result.is_err(),
            "old per-key path must fail on a missing key, not silently omit it"
        );

        let new_path_result = store.load_batch_outcomes(written_with_missing);
        assert!(
            new_path_result.is_err(),
            "the production read-back helper must fail on a missing key exactly like the old \
             per-key path, preserving observe_bulk_batch's documented all-or-nothing read-back \
             contract"
        );

        // Contrast: `load_many` — the helper issue #182 initially suggested
        // reusing outright — has different semantics on purpose (issue
        // #139): it skips a missing key with a warning instead of failing,
        // so its output is shorter than its input. That is exactly the
        // divergence `observe_bulk_batch`'s read-back must not inherit,
        // because its caller (`reconcile_scanned_batch_if_current`) zips
        // this function's result 1:1 against `items`/`written` by position
        // — a silently shortened output would misalign every outcome after
        // the missing key, not just drop the missing one.
        let load_many_result = store.load_many(&keys_with_missing).unwrap();
        assert_eq!(
            load_many_result.len(),
            keys_with_missing.len() - 1,
            "load_many is expected to silently skip the missing key -- this is exactly why \
             observe_bulk_batch's read-back does not call it directly"
        );
    }

    /// Issue #154's core equality: a rebuild scoped to the sessions that
    /// actually deferred must produce exactly what a full-ledger rebuild
    /// would, including leaving untouched sessions' rollups alone.
    ///
    /// The failure this guards against is subtle — a scoped rebuild that
    /// deletes globally but re-inserts only for the scoped set would wipe
    /// every other session's rollups, and every "did the changed session
    /// come out right?" assertion would still pass.
    #[test]
    fn a_scoped_rollup_rebuild_matches_a_full_one_and_leaves_other_sessions_intact() {
        let (_directory, store) = store();

        // Two sessions observed and fully rolled up.
        let settled = rich_session("settled");
        let generation = store.begin_scan().unwrap().max(1);
        let settled_key = store
            .observe_bulk(Path::new("settled.jsonl"), &settled, generation)
            .unwrap()
            .stored
            .key;
        store.rebuild_rollups().unwrap();
        let settled_rollups = rollup_rows(&store, &settled_key);
        assert!(
            !settled_rollups.is_empty(),
            "fixture must produce rollup rows to be worth anything"
        );

        // A third session now defers, so only it is pending.
        let changed = rich_session("changed");
        let generation = store.begin_scan().unwrap().max(1);
        let changed_key = store
            .observe_bulk(Path::new("changed.jsonl"), &changed, generation)
            .unwrap()
            .stored
            .key;

        let outcome = store.rebuild_rollups_if_stale_reporting_scope().unwrap();
        assert_eq!(
            outcome,
            RollupRebuildOutcome::Scoped { sessions: 1 },
            "only the session that deferred should have been rebuilt"
        );

        // The untouched session's rollups survive byte-for-byte...
        assert_eq!(
            rollup_rows(&store, &settled_key),
            settled_rollups,
            "a scoped rebuild must not disturb sessions that did not defer"
        );

        // ...and the changed one matches what a full rebuild produces.
        let scoped = rollup_rows(&store, &changed_key);
        store.rebuild_rollups().unwrap();
        assert_eq!(
            rollup_rows(&store, &changed_key),
            scoped,
            "a scoped rebuild must produce exactly what a full rebuild would"
        );
        assert_eq!(rollup_rows(&store, &settled_key), settled_rollups);
    }

    /// A database left by a build that recorded only the boolean marker has
    /// no per-session rows to scope by. Rebuilding nothing for it would
    /// silently leave stale rollups serving queries, so it must fall back to
    /// the whole ledger.
    #[test]
    fn a_stale_marker_with_no_recorded_sessions_still_rebuilds_everything() {
        let (_directory, store) = store();
        let fixture = rich_session("legacy-marker");
        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe_bulk(Path::new("legacy-marker.jsonl"), &fixture, generation)
            .unwrap()
            .stored
            .key;

        // Exactly what an older build left behind: the marker set, and no
        // record of which sessions it covers.
        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "DELETE FROM history_meta WHERE key LIKE 'rollups_pending:%'",
                    [],
                )
                .unwrap();
        }

        let outcome = store.rebuild_rollups_if_stale_reporting_scope().unwrap();
        assert_eq!(
            outcome,
            RollupRebuildOutcome::EntireLedger,
            "an unscoped marker must not be treated as nothing to do"
        );
        assert!(
            !rollup_rows(&store, &key).is_empty(),
            "the fallback must actually rebuild the rollups the marker covered"
        );
    }

    /// The invariant the original code was careful about, preserved: the
    /// marker and the per-session rows are cleared in the same transaction
    /// as the rebuild, so nothing can observe a cleared marker alongside
    /// rollups that are still stale.
    #[test]
    fn a_completed_rebuild_leaves_no_marker_and_no_pending_rows() {
        let (_directory, store) = store();
        let fixture = rich_session("cleared");
        let generation = store.begin_scan().unwrap().max(1);
        store
            .observe_bulk(Path::new("cleared.jsonl"), &fixture, generation)
            .unwrap();
        assert!(store.rollups_are_stale().unwrap());

        store.rebuild_rollups_if_stale().unwrap();

        assert!(!store.rollups_are_stale().unwrap());
        let connection = store.connection().unwrap();
        assert_eq!(
            pending_rollup_session_count(&connection).unwrap(),
            0,
            "pending rows must not outlive the rebuild that covered them"
        );
    }

    /// Every `rollup_*` row for one session, ordered, for equality checks.
    fn rollup_rows(store: &HistoryStore, key: &str) -> Vec<String> {
        let connection = store.connection().unwrap();
        let mut rows = Vec::new();
        for table in [
            "rollup_token_totals",
            "rollup_tool_metrics",
            "rollup_mutation_chains",
            "rollup_tool_dimensions",
        ] {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT * FROM {table} WHERE session_key = ?1 ORDER BY hour_bucket"
                ))
                .unwrap();
            let columns = statement.column_count();
            let mut query = statement.query([key]).unwrap();
            while let Some(row) = query.next().unwrap() {
                let mut rendered = String::from(table);
                for index in 0..columns {
                    let value: rusqlite::types::Value = row.get(index).unwrap();
                    rendered.push_str(&format!("|{value:?}"));
                }
                rows.push(rendered);
            }
        }
        rows.sort();
        rows
    }

    #[test]
    fn interrupted_bulk_scan_rebuilds_stale_rollups_on_next_open() {
        // Crash-safety net for issue #132: simulates a process killed after
        // `observe_bulk` committed facts (and the durable `rollups_stale`
        // marker) in the same transaction, but before the scan's completion
        // ever called `rebuild_rollups`. The read path serves whole-hour
        // buckets straight from `rollup_*`, so the next `HistoryStore::open`
        // must detect the marker and rebuild before returning — never hand
        // back a store whose rollups are missing or behind its facts.
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let fixture = rich_session("interrupted");
        let key;
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            let outcome = store
                .observe_bulk(Path::new("interrupted.jsonl"), &fixture, generation)
                .unwrap();
            assert!(outcome.rollups_deferred);
            key = outcome.stored.key;
            assert!(store.rollups_are_stale().unwrap());
            // Dropped here without ever calling `rebuild_rollups` — the
            // simulated crash. `store` (and its connection) goes out of
            // scope; nothing further is written to this database file.
        }

        let reopened = HistoryStore::open(&path).unwrap();
        assert!(
            !reopened.rollups_are_stale().unwrap(),
            "reopening an archive with a stale marker must rebuild before returning"
        );

        let windows: Vec<RangeWindow> = vec![(None, None)];
        let from_ledger = reopened
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);
        let expected = &expected[0];
        match from_ledger[0].get(&key) {
            Some(actual) => {
                assert_eq!(&actual.tokens, &expected.tokens);
                assert_eq!(&actual.tool_metrics, &expected.tool_metrics);
            }
            None => {
                panic!("rebuilt rollups must still serve this session's data, not silently omit it")
            }
        }
    }

    #[test]
    fn ledger_range_totals_include_cache_creation_tokens_across_rollup_and_edge_reads() {
        // Regression guard for the AGENTS.md ledger-rollup-dimension
        // invariant (#112): `rollup_token_totals` must carry
        // `cache_creation_input_tokens`, or a window that spans a whole-hour
        // rollup bucket plus sub-hour edges silently drops the
        // cache-creation dimension for the rollup-served bucket while still
        // reporting it correctly for the edge-served buckets — a partial,
        // silent under-count rather than an obviously wrong total.
        let (_directory, store) = store();
        let mut fixture = session("cache-creation-golden", 0);
        let event = |at: &str, cache_creation: u64| TokenHistoryPoint {
            timestamp: timestamp(at),
            model: Some("gpt-test".into()),
            service_tier: None,
            request_input_tokens: Some(100),
            total_tokens: 0,
            delta: TokenTotals {
                input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_input_tokens: cache_creation,
                output_tokens: 20,
                reasoning_output_tokens: 0,
                total_tokens: 120,
                ..Default::default()
            },
        };
        // Bucket 0 (00:00-01:00) and bucket 2 (02:00-03:00) are edge-served
        // by the window below; bucket 1 (01:00-02:00) is fully inside it and
        // is rollup-served. Non-zero cache-creation tokens in at least two
        // distinct hour buckets, including the rollup-served one, are
        // exactly what a fact-table-only fix cannot get right.
        fixture.tokens_history = vec![
            event("2026-01-01T00:30:00Z", 40),
            event("2026-01-01T01:15:00Z", 15),
            event("2026-01-01T01:45:00Z", 10),
            event("2026-01-01T02:45:00Z", 10),
        ];
        let mut total = TokenTotals::default();
        for point in &fixture.tokens_history {
            total += &point.delta;
        }
        fixture.tokens_total = total;
        fixture.last_event_at = timestamp("2026-01-01T02:45:00Z");

        let generation = store.begin_scan().unwrap().max(1);
        let path = Path::new("cache-creation-golden.jsonl");
        let mut previous = fixture.clone();
        previous.tokens_history.truncate(3);
        for point in &mut previous.tokens_history {
            point.delta.cache_creation_input_tokens = 0;
        }
        previous.tokens_total =
            previous
                .tokens_history
                .iter()
                .fold(TokenTotals::default(), |mut total, point| {
                    total += &point.delta;
                    total
                });
        previous.last_event_at = previous.tokens_history[2].timestamp;
        let key = store.observe(path, &previous, generation).unwrap().key;
        store
            .connection()
            .unwrap()
            .execute(
                "DELETE FROM rollup_token_totals WHERE session_key = ?1 AND hour_bucket = ?2",
                params![key, hour_bucket(previous.last_event_at.timestamp_millis())],
            )
            .unwrap();
        assert_eq!(store.observe(path, &fixture, generation).unwrap().key, key);
        fixture.last_event_at = timestamp("2026-01-01T02:46:00Z");
        assert_eq!(store.observe(path, &fixture, generation).unwrap().key, key);

        // Both bounds land inside a bucket (not on an hour boundary), so
        // this single call exercises a whole-bucket rollup read (bucket 1)
        // together with two partial-edge event reads (the tails of buckets
        // 0 and 2) in one query — the exact combination the AGENTS.md
        // invariant calls out.
        let windows: Vec<RangeWindow> = vec![(
            Some(timestamp("2026-01-01T00:15:00Z")),
            Some(timestamp("2026-01-01T02:50:00Z")),
        )];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);

        assert_eq!(
            expected[0].tokens.cache_creation_input_tokens, 75,
            "fixture sanity check: 40 + 25 + 10"
        );
        let actual = from_ledger[0]
            .get(&key)
            .expect("window has data for this session");
        assert_eq!(
            actual.tokens.cache_creation_input_tokens,
            expected[0].tokens.cache_creation_input_tokens,
            "ledger cache-creation tokens must match the in-memory oracle across rollup and edge reads"
        );
        assert_eq!(&actual.tokens, &expected[0].tokens);
    }

    #[test]
    fn cache_write_durations_match_oracle_across_migration_replay_and_rollup_paths() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("history.sqlite3");
        let file = Path::new("cache-write-duration-golden.jsonl");
        let initialize = |events: &[(u64, u64, u64, &str)]| {
            let mut fixture = session("cache-write-duration-golden", 0);
            fixture.harness = claude_code_provider_id();
            fixture.storage_id =
                crate::model::storage_id_for_session(&fixture.harness, &fixture.id);
            fixture.model = Some("claude-test".into());
            fixture.tokens_history = events
                .iter()
                .enumerate()
                .map(
                    |(index, &(total_writes, five_minutes, one_hour, at))| TokenHistoryPoint {
                        timestamp: timestamp(at),
                        model: fixture.model.clone(),
                        service_tier: None,
                        request_input_tokens: Some(100),
                        total_tokens: (index as u64 + 1) * 120,
                        delta: TokenTotals {
                            input_tokens: 100,
                            cached_input_tokens: 4,
                            output_tokens: 20,
                            total_tokens: 120,
                            cache_creation_input_tokens: total_writes,
                            cache_creation_5m_input_tokens: five_minutes,
                            cache_creation_1h_input_tokens: one_hour,
                            ..Default::default()
                        },
                    },
                )
                .collect();
            fixture.last_event_at = fixture.tokens_history.last().unwrap().timestamp;
            fixture.tokens_total =
                fixture
                    .tokens_history
                    .iter()
                    .fold(TokenTotals::default(), |mut total, event| {
                        total += &event.delta;
                        total
                    });
            fixture.tokens_by_model =
                HashMap::from([(fixture.model.clone().unwrap(), fixture.tokens_total.clone())]);
            fixture.turns = fixture
                .tokens_history
                .chunks(2)
                .enumerate()
                .map(|(index, events)| TurnInfo {
                    turn_id: format!("turn-{index}"),
                    model: fixture.model.clone(),
                    tokens: events
                        .iter()
                        .fold(TokenTotals::default(), |mut totals, event| {
                            totals += &event.delta;
                            totals
                        }),
                    ..Default::default()
                })
                .collect();
            fixture.total_turns = fixture.turns.len() as u32;
            fixture.category_totals = crate::telemetry::category_totals(&fixture.turns);
            fixture
        };
        let windows = [(
            Some(timestamp("2026-01-01T00:15:00Z")),
            Some(timestamp("2026-01-01T03:50:00Z")),
        )];
        let events = [
            (30, 5, 20, "2026-01-01T00:30:00Z"),  // partial starting hour
            (20, 12, 8, "2026-01-01T01:15:00Z"),  // whole hour, source replay
            (25, 3, 15, "2026-01-01T02:25:00Z"),  // whole hour, appended
            (30, 10, 17, "2026-01-01T03:45:00Z"), // partial ending hour
        ];
        let legacy = initialize(&[(30, 0, 0, events[0].3), (20, 0, 0, events[1].3)]);
        let key = {
            let store = HistoryStore::open(&database).unwrap();
            store.observe(file, &legacy, 1).unwrap().key
        };
        rewind_database_to_version(&database, 18);
        let store = HistoryStore::open(&database).unwrap();
        let assert_window = |fixture: &Session, expected: (u64, u64, u64, u64)| {
            let range = fixture.range_totals_multi(&windows).remove(0);
            let actual = store
                .range_totals_multi(std::slice::from_ref(&key), &windows)
                .unwrap()
                .remove(0)
                .remove(&key)
                .unwrap();
            let totals = &range.tokens;
            assert_eq!(
                (
                    totals.cache_creation_input_tokens,
                    totals.cache_creation_5m_input_tokens,
                    totals.cache_creation_1h_input_tokens,
                    totals.unclassified_cache_creation_input_tokens()
                ),
                expected
            );
            assert_eq!(actual.tokens, range.tokens);
            assert_eq!(actual.buckets[0].tokens, range.buckets[0].tokens);
            let provider = store
                .token_totals_by_provider(windows[0].0, windows[0].1)
                .unwrap();
            assert_eq!(provider["claude_code"].tokens, range.tokens);
        };

        assert_window(&legacy, (50, 0, 0, 50));
        let replay = initialize(&events[..3]);
        assert_eq!(store.observe(file, &replay, 1).unwrap().key, key);
        assert_window(&replay, (75, 20, 43, 12));

        let complete = initialize(&events);
        let observed = store.observe_bulk(file, &complete, 1).unwrap();
        assert_eq!(observed.stored.key, key);
        assert!(observed.rollups_deferred);
        assert!(store.rebuild_rollups_if_stale().unwrap());
        assert_window(&complete, (105, 30, 60, 15));
        let stale_events = events.map(|(total, _, _, at)| (total, 0, 0, at));
        let stale = store.observe(file, &initialize(&stale_events), 1).unwrap();
        assert_eq!(stale.key, key);
        assert_eq!(stale.session.tokens_total, complete.tokens_total);
        assert_eq!(stale.session.tokens_by_model, complete.tokens_by_model);
        assert_eq!(stale.session.turns, complete.turns);
        assert_window(&complete, (105, 30, 60, 15));

        let suffix = (5, 1, 2, "2026-01-01T03:49:00Z");
        let extended = initialize(&[stale_events.as_slice(), &[suffix]].concat());
        let expected = initialize(&[events.as_slice(), &[suffix]].concat());
        let observed = store.observe(file, &extended, 1).unwrap();
        assert_eq!(observed.key, key);
        assert_eq!(observed.session.tokens_total, expected.tokens_total);
        assert_eq!(observed.session.tokens_by_model, expected.tokens_by_model);
        assert_eq!(observed.session.turns, expected.turns);
        assert_window(&expected, (110, 31, 62, 17));

        let rates = crate::rates::RateCard::load_bundled().unwrap();
        let now = windows[0].1.unwrap();
        let detail = crate::query_desktop::price_session_details(observed.session, &rates, now);
        let range = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let (price, _) = crate::query::price_range_totals(
            &rates,
            "claude_code",
            &range[0][&key],
            crate::query::RateTable::Plan,
            now,
        );
        assert_eq!(price, Some(detail.pricing.plan.total));
    }

    #[test]
    fn ledger_range_totals_include_tool_origin_across_rollup_and_edge_reads() {
        // Golden regression guard for the AGENTS.md ledger-rollup-dimension
        // invariant, applied to issue #44's tool-origin dimension:
        // `rollup_tool_metrics` must carry `core_origin_calls`,
        // `mcp_origin_calls`, `provider_origin_calls`, and
        // `unknown_origin_calls`, or a window that spans a whole-hour
        // rollup bucket plus sub-hour edges silently drops the origin
        // dimension for the rollup-served bucket while still reporting it
        // correctly for the edge-served buckets. Mirrors
        // `ledger_range_totals_include_cache_creation_tokens_across_rollup_and_edge_reads`'s
        // shape exactly, one dimension level down (tool metrics, not
        // tokens).
        let (_directory, store) = store();
        let mut fixture = session("tool-origin-golden", 0);
        let call = |at: &str, id: &str, origin: ToolOrigin| ToolObservation {
            call_id: id.into(),
            turn_id: Some("t1".into()),
            harness: codex_provider_id(),
            model: Some("gpt-test".into()),
            timestamp: timestamp(at),
            kind: ToolKind::Read,
            name: "tool".into(),
            namespace: None,
            providers: Vec::new(),
            effective_tools: Vec::new(),
            target: None,
            resource_id: None,
            origin,
            shell_family: None,
            language: None,
            outcome: ToolOutcome::Success,
            duration_ms: Some(1),
            output_bytes: 1,
        };
        // Bucket 0 (00:00-01:00) and bucket 2 (02:00-03:00) are edge-served
        // by the window below; bucket 1 (01:00-02:00) is fully inside it and
        // is rollup-served. Non-zero, distinct-origin calls land in the
        // rollup-served bucket (mcp, provider) as well as both edge buckets
        // (core in bucket 0, unknown in bucket 2) — exactly the combination
        // a fact-table-only fix cannot get right.
        fixture.tool_observations = vec![
            call("2026-01-01T00:30:00Z", "edge-core", ToolOrigin::Core),
            call("2026-01-01T01:10:00Z", "rollup-mcp-1", ToolOrigin::Mcp),
            call("2026-01-01T01:20:00Z", "rollup-mcp-2", ToolOrigin::Mcp),
            call(
                "2026-01-01T01:40:00Z",
                "rollup-provider",
                ToolOrigin::Provider,
            ),
            call("2026-01-01T02:45:00Z", "edge-unknown", ToolOrigin::Unknown),
        ];
        fixture.last_event_at = timestamp("2026-01-01T02:45:00Z");

        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe(Path::new("tool-origin-golden.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        // Both bounds land inside a bucket (not on an hour boundary), so
        // this single call exercises a whole-bucket rollup read (bucket 1)
        // together with two partial-edge event reads (the tails of buckets
        // 0 and 2) in one query.
        let windows: Vec<RangeWindow> = vec![(
            Some(timestamp("2026-01-01T00:15:00Z")),
            Some(timestamp("2026-01-01T02:50:00Z")),
        )];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);

        assert_eq!(
            expected[0].tool_metrics.core_origin_calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected[0].tool_metrics.mcp_origin_calls, 2,
            "fixture sanity check"
        );
        assert_eq!(
            expected[0].tool_metrics.provider_origin_calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected[0].tool_metrics.unknown_origin_calls, 1,
            "fixture sanity check"
        );
        let actual = from_ledger[0]
            .get(&key)
            .expect("window has data for this session");
        assert_eq!(
            &actual.tool_metrics, &expected[0].tool_metrics,
            "ledger tool-origin counters must match the in-memory oracle across rollup and edge reads"
        );
    }

    #[test]
    fn ledger_range_totals_include_open_set_dimensions_across_rollup_and_edge_reads() {
        // Golden regression guard for the AGENTS.md ledger-rollup-dimension
        // invariant, applied to issue #44's open-set dimensions: MCP server
        // identity, shell command family, and language must be served from
        // `rollup_tool_dimensions` for the whole-hour bucket and from
        // `durable_tool_dimension_events` for the sub-hour edges, or a
        // window spanning both silently drops the rollup-served bucket's
        // contribution. `context_source` is exercised too, from
        // `rollup_token_totals`/`durable_token_events` via
        // `context_source_breakdown` — proving that dimension's derivation
        // is also rollup+edge correct without a table of its own.
        let (_directory, store) = store();
        let mut fixture = session("open-set-dimension-golden", 0);
        let call = |at: &str,
                    id: &str,
                    providers: &[&str],
                    shell_family: Option<&str>,
                    language: Option<&str>| ToolObservation {
            call_id: id.into(),
            turn_id: Some("t1".into()),
            harness: codex_provider_id(),
            model: Some("gpt-test".into()),
            timestamp: timestamp(at),
            kind: if shell_family.is_some() {
                ToolKind::Command
            } else {
                ToolKind::Read
            },
            name: "tool".into(),
            namespace: None,
            providers: providers.iter().map(|p| (*p).to_owned()).collect(),
            effective_tools: Vec::new(),
            target: None,
            resource_id: None,
            origin: ToolOrigin::Core,
            shell_family: shell_family.map(str::to_owned),
            language: language.map(str::to_owned),
            outcome: ToolOutcome::Success,
            duration_ms: Some(1),
            output_bytes: 1,
        };
        // Bucket 0 (00:00-01:00) and bucket 2 (02:00-03:00) are edge-served
        // by the window below; bucket 1 (01:00-02:00) is fully inside it
        // and is rollup-served. mcp_server activity spans both an edge
        // bucket (alpha_server, bucket 0) and the rollup bucket
        // (beta_server); a third mcp_server value (gamma_server) lands in
        // the other edge bucket; shell_family and language activity land
        // only in the rollup bucket — the exact combination a
        // fact-table-only fix cannot get right for any of the three.
        fixture.tool_observations = vec![
            call(
                "2026-01-01T00:30:00Z",
                "edge-mcp-a",
                &["alpha_server"],
                None,
                None,
            ),
            call(
                "2026-01-01T01:10:00Z",
                "rollup-mcp",
                &["beta_server"],
                None,
                None,
            ),
            call(
                "2026-01-01T01:20:00Z",
                "rollup-shell",
                &[],
                Some("npm"),
                None,
            ),
            call(
                "2026-01-01T01:30:00Z",
                "rollup-lang",
                &[],
                None,
                Some("rust"),
            ),
            call(
                "2026-01-01T02:45:00Z",
                "edge-mcp-b",
                &["gamma_server"],
                None,
                None,
            ),
        ];
        let token_event =
            |at: &str, cached: u64, cache_creation: u64, input: u64| TokenHistoryPoint {
                timestamp: timestamp(at),
                model: Some("gpt-test".into()),
                service_tier: None,
                request_input_tokens: Some(input),
                total_tokens: 0,
                delta: TokenTotals {
                    input_tokens: input,
                    cached_input_tokens: cached,
                    cache_creation_input_tokens: cache_creation,
                    output_tokens: 1,
                    reasoning_output_tokens: 0,
                    total_tokens: input + 1,
                    ..Default::default()
                },
            };
        // context_source: conversation_cache lands in the edge bucket,
        // newly_cached_context in the rollup bucket — both derived purely
        // from these already-rollup+edge-correct token totals.
        fixture.tokens_history = vec![
            token_event("2026-01-01T00:35:00Z", 40, 0, 40),
            token_event("2026-01-01T01:25:00Z", 0, 25, 25),
        ];
        let mut total = TokenTotals::default();
        for point in &fixture.tokens_history {
            total += &point.delta;
        }
        fixture.tokens_total = total;
        fixture.last_event_at = timestamp("2026-01-01T02:45:00Z");

        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe(
                Path::new("open-set-dimension-golden.jsonl"),
                &fixture,
                generation,
            )
            .unwrap()
            .key;

        // Both bounds land inside a bucket (not on an hour boundary), so
        // this single call exercises a whole-bucket rollup read (bucket 1)
        // together with two partial-edge event reads (the tails of
        // buckets 0 and 2) in one query.
        let windows: Vec<RangeWindow> = vec![(
            Some(timestamp("2026-01-01T00:15:00Z")),
            Some(timestamp("2026-01-01T02:50:00Z")),
        )];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);

        let expected_dimensions = &expected[0].tool_dimensions;
        assert_eq!(
            expected_dimensions["mcp_server"]["alpha_server"].calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["mcp_server"]["beta_server"].calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["mcp_server"]["gamma_server"].calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["shell_family"]["npm"].calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["language"]["rust"].calls, 1,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["context_source"]["conversation_cache"].tokens, 40,
            "fixture sanity check"
        );
        assert_eq!(
            expected_dimensions["context_source"]["newly_cached_context"].tokens, 25,
            "fixture sanity check"
        );

        let actual = from_ledger[0]
            .get(&key)
            .expect("window has data for this session");
        assert_eq!(
            &actual.tool_dimensions, expected_dimensions,
            "ledger open-set dimension totals must match the in-memory oracle across rollup and edge reads"
        );
    }

    #[test]
    fn appended_history_keeps_ledger_and_oracle_equal() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixture = rich_session("append");
        let key = store
            .observe(Path::new("append.jsonl"), &fixture, generation)
            .unwrap()
            .key;
        // Append: more events, another straddling mutation, one more finding.
        fixture.tokens_history.push(TokenHistoryPoint {
            timestamp: timestamp("2026-01-03T04:00:00Z"),
            model: Some("gpt-a".into()),
            service_tier: Some("fast".into()),
            request_input_tokens: Some(15),
            total_tokens: 0,
            delta: totals(15),
        });
        fixture.tool_observations.push(tool(
            "2026-01-03T05:00:00Z",
            crate::model::ToolKind::Mutation,
            ToolOutcome::Success,
            Some("gpt-a"),
            Some("t1"),
            Some("hash-x"),
        ));
        fixture.optimization_findings.push(OptimizationFinding {
            rule_id: "rule-a".into(),
            severity: "warning".into(),
            avoidable_calls: 2,
            timestamp: Some(timestamp("2026-01-03T06:00:00Z")),
            ..OptimizationFinding::default()
        });
        fixture.last_event_at = timestamp("2026-01-03T06:00:00Z");
        store
            .observe(Path::new("append.jsonl"), &fixture, generation)
            .unwrap();

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            (None, None),
            (bound("2026-01-03T00:00:00Z"), None),
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-02T12:00:00Z")),
        ];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);
        for (window_index, expected_range) in expected.iter().enumerate() {
            let actual = from_ledger[window_index]
                .get(&key)
                .expect("window has data after append");
            assert_eq!(
                &actual.tokens, &expected_range.tokens,
                "window {window_index}"
            );
            assert_eq!(
                &actual.buckets, &expected_range.buckets,
                "window {window_index}"
            );
            assert_eq!(
                &actual.tool_metrics, &expected_range.tool_metrics,
                "window {window_index}"
            );
            assert_eq!(
                actual.optimization_findings_count, expected_range.optimization_findings_count,
                "window {window_index}"
            );
        }
    }

    #[test]
    fn metadata_overlay_marks_diverged_history_dirty_and_observe_clears_it() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixture = rich_session("overlay");
        let key = store
            .observe(Path::new("overlay.jsonl"), &fixture, generation)
            .unwrap()
            .key;
        // Same history, new display name: overlay stays clean.
        fixture.thread_name = Some("Renamed".into());
        store.update_snapshot(&fixture).unwrap();
        assert!(store.dirty_session_keys().unwrap().is_empty());

        // History advanced without an observe (the failed-persist scenario):
        // the overlay must durably mark the ledger facts untrustworthy.
        fixture.tokens_history.push(TokenHistoryPoint {
            timestamp: timestamp("2026-01-04T00:00:00Z"),
            model: Some("gpt-a".into()),
            service_tier: None,
            request_input_tokens: Some(5),
            total_tokens: 0,
            delta: totals(5),
        });
        store.update_snapshot(&fixture).unwrap();
        assert_eq!(store.dirty_session_keys().unwrap(), vec![key.clone()]);

        // A successful observe realigns facts and clears the marking.
        store
            .observe(Path::new("overlay.jsonl"), &fixture, generation)
            .unwrap();
        assert!(store.dirty_session_keys().unwrap().is_empty());
        let windows: Vec<RangeWindow> = vec![(None, None)];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = &fixture.range_totals_multi(&windows)[0];
        assert_eq!(&from_ledger[0][&key].tokens, &expected.tokens);
    }

    #[test]
    fn update_snapshot_batch_writes_many_sessions_in_one_transaction_matching_individual_calls() {
        // Issue #141: `update_snapshot_batch` is the actual write-count
        // reduction for the session-index overlay's metadata-only write
        // path — one COMMIT for the whole batch instead of one per session,
        // mirroring what `observe_bulk_batch` already proved for the scan's
        // own write path. Proves the batched call produces the same
        // materialized snapshots (and the same dirty-marking outcome) as
        // calling `update_snapshot` once per session.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixtures = [
            rich_session("overlay-batch-a"),
            rich_session("overlay-batch-b"),
            rich_session("overlay-batch-c"),
        ];
        let mut keys = Vec::with_capacity(fixtures.len());
        for (index, fixture) in fixtures.iter().enumerate() {
            let path = PathBuf::from(format!("overlay-batch-{index}.jsonl"));
            keys.push(store.observe(&path, fixture, generation).unwrap().key);
        }
        for fixture in &mut fixtures {
            fixture.thread_name = Some("Batched Overlay".into());
        }

        let outcomes = store.update_snapshot_batch(&fixtures).unwrap();
        assert_eq!(outcomes.len(), fixtures.len());
        for (outcome, key) in outcomes.iter().zip(&keys) {
            assert_eq!(&outcome.key, key);
            assert_eq!(
                outcome.session.thread_name.as_deref(),
                Some("Batched Overlay")
            );
        }
        // Same history, new display name only: none of these are dirty.
        assert!(store.dirty_session_keys().unwrap().is_empty());

        for key in &keys {
            let reloaded = store.load_one(key).unwrap();
            assert_eq!(
                reloaded.session.thread_name.as_deref(),
                Some("Batched Overlay"),
                "batched write for {key} must be durable"
            );
        }
    }

    #[test]
    fn update_snapshot_batch_rolls_back_the_whole_batch_on_one_unknown_session() {
        // Documents and locks in `update_snapshot_batch`'s failure contract,
        // mirroring `observe_bulk_batch_rolls_back_the_whole_batch_on_one_bad_item`:
        // one item's error must not leave the rest of the batch half-written,
        // because the caller's fallback (`AppState::persist_session_metadata_batch`
        // retrying the batch one session at a time via `update_snapshot`)
        // depends on nothing from the failed attempt being durable.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut good = rich_session("overlay-good");
        store
            .observe(Path::new("overlay-good.jsonl"), &good, generation)
            .unwrap();
        good.thread_name = Some("Should Not Persist".into());
        // Never observed, so `update_snapshot_in_transaction` bails on its
        // "unknown durable session" check.
        let unknown = rich_session("overlay-unknown");

        assert!(store.update_snapshot_batch(&[good, unknown]).is_err());

        let reloaded = store
            .load_one(&crate::model::storage_id_for_session(
                &codex_provider_id(),
                "overlay-good",
            ))
            .unwrap();
        assert_ne!(
            reloaded.session.thread_name.as_deref(),
            Some("Should Not Persist"),
            "a failed batch must roll back every item, including ones that individually succeeded"
        );
    }

    #[test]
    fn overlay_thread_names_patches_only_the_one_field_and_preserves_everything_else() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let fixture = rich_session("overlay-name-only");
        let key = store
            .observe(Path::new("overlay-name-only.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        store
            .overlay_thread_names(&[(key.clone(), Some("Renamed via overlay".into()))])
            .unwrap();

        let reloaded = store.load_one(&key).unwrap();
        assert_eq!(
            reloaded.session.thread_name.as_deref(),
            Some("Renamed via overlay")
        );
        // Every field this pass never touches must survive byte-for-byte.
        let mut expected = fixture.clone();
        expected.thread_name = Some("Renamed via overlay".into());
        expected.storage_id = key.clone();
        assert_eq!(reloaded.session.tokens_history, expected.tokens_history);
        assert_eq!(
            reloaded.session.tool_observations,
            expected.tool_observations
        );
        assert_eq!(
            reloaded.session.optimization_findings,
            expected.optimization_findings
        );
        assert_eq!(reloaded.session.tokens_total, expected.tokens_total);
    }

    /// The read path that actually matters. `load_one` serves one session on
    /// demand; `stream_sessions` is what hydration walks at startup, and an
    /// overlay that only survived the former would look correct in a unit
    /// test and silently revert for every session in the app.
    #[test]
    fn overlay_thread_name_survives_hydration_not_just_a_single_load() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let fixture = rich_session("overlay-hydration");
        let key = store
            .observe(Path::new("overlay-hydration.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        store
            .overlay_thread_names(&[(key.clone(), Some("Renamed via overlay".into()))])
            .unwrap();

        let mut hydrated = Vec::new();
        store
            .stream_sessions(|stored| hydrated.push(stored))
            .unwrap();

        let session = hydrated
            .iter()
            .find(|stored| stored.key == key)
            .expect("hydration must return the overlaid session");
        assert_eq!(
            session.session.thread_name.as_deref(),
            Some("Renamed via overlay"),
            "hydration must honour the durable overlay, not the snapshot's stale name"
        );
    }

    /// Why the overlay needs two columns rather than one nullable column.
    ///
    /// The session index legitimately produces "this session has no name" —
    /// a name the user removed. With a single nullable column, that is
    /// indistinguishable from "no overlay recorded", and the read path would
    /// fall back to the snapshot and resurrect the deleted name.
    #[test]
    fn overlay_can_clear_a_thread_name_without_resurrecting_the_snapshot_value() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixture = rich_session("overlay-clear");
        fixture.thread_name = Some("Name from the transcript".into());
        let key = store
            .observe(Path::new("overlay-clear.jsonl"), &fixture, generation)
            .unwrap()
            .key;
        assert_eq!(
            store.load_one(&key).unwrap().session.thread_name.as_deref(),
            Some("Name from the transcript")
        );

        store.overlay_thread_names(&[(key.clone(), None)]).unwrap();

        assert_eq!(
            store.load_one(&key).unwrap().session.thread_name,
            None,
            "clearing a name must stick, not fall back to the snapshot's copy"
        );
    }

    /// The mechanism of the #141 fix, asserted directly rather than inferred
    /// from a timing.
    ///
    /// The old overlay read the whole snapshot blob, deserialized it,
    /// patched one field, re-serialized, and wrote an entirely new snapshot
    /// row — roughly 300 KB read and 300 KB written per changed session at
    /// field scale, to change one short string, ~400 times per pass. If a
    /// future change reintroduces a snapshot rewrite here, this fails even
    /// though every behavioural test above would still pass.
    #[test]
    fn overlay_thread_names_does_not_rewrite_the_session_snapshot() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let fixture = rich_session("overlay-no-rewrite");
        let key = store
            .observe(Path::new("overlay-no-rewrite.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        let snapshot_state = |store: &HistoryStore| -> (i64, i64, Vec<u8>) {
            let connection = store.connection().unwrap();
            connection
                .query_row(
                    "SELECT d.current_snapshot_version, COUNT(s2.version), s.session_json
                     FROM durable_sessions d
                     JOIN session_snapshots s
                       ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
                     JOIN session_snapshots s2 ON s2.session_key = d.session_key
                     WHERE d.session_key = ?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };

        let (version_before, rows_before, json_before) = snapshot_state(&store);

        store
            .overlay_thread_names(&[(key.clone(), Some("Renamed via overlay".into()))])
            .unwrap();

        let (version_after, rows_after, json_after) = snapshot_state(&store);
        assert_eq!(
            version_after, version_before,
            "an overlay must not bump the snapshot version"
        );
        assert_eq!(
            rows_after, rows_before,
            "an overlay must not add a snapshot row"
        );
        assert_eq!(
            json_after, json_before,
            "an overlay must not rewrite a single byte of session content"
        );
        // And the name still reads back, so this is not passing by doing
        // nothing at all.
        assert_eq!(
            store.load_one(&key).unwrap().session.thread_name.as_deref(),
            Some("Renamed via overlay")
        );
    }

    /// The overlay is a storage optimization, not a change to which value
    /// wins. A full snapshot write makes `session_json`'s own `thread_name`
    /// authoritative again and clears the overlay — so behaviour after a
    /// re-observe or a rebuild is identical to before the column existed,
    /// rather than a stale overlay shadowing freshly written content.
    #[test]
    fn a_full_snapshot_write_clears_the_overlay_so_it_cannot_shadow_new_content() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let fixture = rich_session("overlay-superseded");
        let key = store
            .observe(Path::new("overlay-superseded.jsonl"), &fixture, generation)
            .unwrap()
            .key;
        store
            .overlay_thread_names(&[(key.clone(), Some("Overlaid".into()))])
            .unwrap();
        assert_eq!(
            store.load_one(&key).unwrap().session.thread_name.as_deref(),
            Some("Overlaid")
        );

        // A later observation carrying different content and its own name.
        let mut updated = rich_session("overlay-superseded");
        updated.thread_name = Some("From the transcript".into());
        updated.working_directory = Some("C:/somewhere/else".into());
        let generation = store.begin_scan().unwrap().max(1);
        store
            .observe(Path::new("overlay-superseded.jsonl"), &updated, generation)
            .unwrap();

        assert_eq!(
            store.load_one(&key).unwrap().session.thread_name.as_deref(),
            Some("From the transcript"),
            "a stale overlay must not shadow a freshly written snapshot's own name"
        );
    }

    /// Pins what `update_snapshot` actually stores, so the doc comment above
    /// it cannot drift back into claiming "metadata-only" contents.
    ///
    /// Issue #38's amended criterion is explicit that local session
    /// snapshots *may* retain message text, and that this is deliberate —
    /// the text backs session-name fallback and search. It is also a hard
    /// blocker for #49's ledger-derived sync, which must project a filtered
    /// view rather than read these rows. Both halves depend on the actual
    /// behaviour being known rather than assumed from a comment, so this
    /// asserts the bytes.
    #[test]
    fn a_stored_snapshot_retains_message_text_as_issue_38_documents() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixture = rich_session("snapshot-contents");
        fixture.first_user_message = Some("a distinctive first prompt".into());
        let key = store
            .observe(Path::new("snapshot-contents.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        let connection = store.connection().unwrap();
        let raw: Vec<u8> = connection
            .query_row(
                "SELECT s.session_json FROM durable_sessions d
                 JOIN session_snapshots s
                   ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
                 WHERE d.session_key = ?1",
                [&key],
                |row| row.get(0),
            )
            .unwrap();
        let stored = String::from_utf8(raw).expect("snapshots are UTF-8 JSON");

        assert!(
            stored.contains("a distinctive first prompt"),
            "session snapshots retain message text by design (#38); if this changed              deliberately, update `update_snapshot`'s doc comment and #49's assumptions              along with it"
        );
    }

    #[test]
    fn overlay_thread_names_never_marks_the_session_dirty() {
        // Unlike `update_snapshot`/`update_snapshot_batch` (see
        // `metadata_overlay_marks_diverged_history_dirty_and_observe_clears_it`),
        // `overlay_thread_names` reads its content straight from the ledger
        // rather than accepting a caller-supplied `Session`, so it cannot
        // introduce the divergence `ledger_dirty` exists to flag — this
        // locks in that it never does, however many times it runs.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let fixture = rich_session("overlay-never-dirty");
        let key = store
            .observe(Path::new("overlay-never-dirty.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        for name in ["First", "Second", "Third"] {
            store
                .overlay_thread_names(&[(key.clone(), Some(name.into()))])
                .unwrap();
            assert!(store.dirty_session_keys().unwrap().is_empty());
        }
    }

    #[test]
    fn overlay_thread_names_batch_rolls_back_on_one_unknown_session() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let good = rich_session("overlay-name-good");
        let good_key = store
            .observe(Path::new("overlay-name-good.jsonl"), &good, generation)
            .unwrap()
            .key;
        let unknown_key =
            crate::model::storage_id_for_session(&codex_provider_id(), "overlay-name-unknown");

        assert!(store
            .overlay_thread_names(&[
                (good_key.clone(), Some("Should Not Persist".into())),
                (unknown_key, Some("Ignored".into())),
            ])
            .is_err());

        let reloaded = store.load_one(&good_key).unwrap();
        assert_ne!(
            reloaded.session.thread_name.as_deref(),
            Some("Should Not Persist"),
            "a failed batch must roll back every item, including ones that individually succeeded"
        );
    }

    #[test]
    fn overlay_thread_names_is_a_no_op_when_the_name_is_already_current() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        let mut fixture = rich_session("overlay-already-current");
        fixture.thread_name = Some("Already Current".into());
        let key = store
            .observe(
                Path::new("overlay-already-current.jsonl"),
                &fixture,
                generation,
            )
            .unwrap()
            .key;

        let snapshot_version = |store: &HistoryStore| -> i64 {
            let connection = store.connection().unwrap();
            connection
                .query_row(
                    "SELECT current_snapshot_version FROM durable_sessions WHERE session_key = ?1",
                    [key.as_str()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let version_before = snapshot_version(&store);

        store
            .overlay_thread_names(&[(key.clone(), Some("Already Current".into()))])
            .unwrap();

        // No-op means no new snapshot version was inserted at all — the
        // strongest available proof that the write path was skipped
        // entirely rather than just producing an identical row.
        assert_eq!(
            snapshot_version(&store),
            version_before,
            "an unchanged thread_name must not create a new snapshot version"
        );
        let reloaded = store.load_one(&key).unwrap();
        assert_eq!(
            reloaded.session.thread_name.as_deref(),
            Some("Already Current")
        );
    }

    #[test]
    fn stream_sessions_matches_load_sessions_content_order_and_stats() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        for id in ["stream-a", "stream-b", "stream-c"] {
            let fixture = rich_session(id);
            let path = Path::new(id).with_extension("jsonl");
            store.observe(&path, &fixture, generation).unwrap();
        }

        let (collected, collected_stats) = store.load_sessions_with_stats().unwrap();

        let mut streamed = Vec::new();
        let streamed_stats = store
            .stream_sessions(|session| streamed.push(session))
            .unwrap();

        assert_eq!(streamed_stats.sessions, collected_stats.sessions);
        assert_eq!(streamed_stats.bytes, collected_stats.bytes);
        assert_eq!(streamed.len(), collected.len());
        for (streamed, collected) in streamed.iter().zip(&collected) {
            assert_eq!(streamed.key, collected.key);
            assert_eq!(streamed.session.id, collected.session.id);
            assert_eq!(streamed.session.thread_name, collected.session.thread_name);
        }
    }

    #[test]
    fn stream_sessions_calls_the_callback_once_per_session_even_when_it_drops_each_one() {
        // Directly exercises the shape `AppState::hydrate_history` relies on
        // for O(one session) peak allocation: the callback receiving and
        // dropping each `StoredSession` before the next row is fetched must
        // still see every session, exactly once.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);
        for id in 0..25 {
            let fixture = rich_session(&format!("stream-drop-{id}"));
            let path = Path::new(&fixture.id).with_extension("jsonl");
            store.observe(&path, &fixture, generation).unwrap();
        }

        let mut seen = std::collections::HashSet::new();
        let stats = store
            .stream_sessions(|session| {
                seen.insert(session.key.clone());
                drop(session);
            })
            .unwrap();
        assert_eq!(stats.sessions, 25);
        assert_eq!(seen.len(), 25);
    }

    /// The exact SQL `stream_sessions`'s snapshot walk runs, kept as its own
    /// constant so the query-plan and row-order tests below exercise the
    /// real statement rather than a hand-copied approximation of it that
    /// could silently drift from the production query.
    const STREAM_SESSIONS_SNAPSHOT_SQL: &str =
        "SELECT d.session_key, d.identity_key, d.first_event_fingerprint, d.collision, s.session_json
             FROM durable_sessions d
             LEFT JOIN session_snapshots s
               ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             ORDER BY d.last_seen_at_ms DESC, d.session_key";

    /// Joins every `detail` column `EXPLAIN QUERY PLAN` reports for `sql`,
    /// one per line, so a test can assert on the planner's actual chosen
    /// plan instead of trusting that an index which merely exists in the
    /// schema is the one SQLite picked.
    fn explain_query_plan(connection: &Connection, sql: &str) -> String {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let details: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        details.join("\n")
    }

    #[test]
    fn stream_sessions_query_plan_has_no_temp_btree_for_order_by() {
        // Issue #168: `stream_sessions`'s snapshot walk used to force SQLite
        // to build a temporary B-tree to satisfy `ORDER BY
        // d.last_seen_at_ms DESC, d.session_key` because no index supported
        // it — that temp B-tree's spilling PMAs are what held ~2.9 GB of
        // private memory against the real corpus the issue measured
        // against. Asserting the index merely *exists* would not catch the
        // actual failure mode: the planner declining to use it looks
        // identical to success from the outside. This asserts on `EXPLAIN
        // QUERY PLAN`'s real output instead.
        let (_directory, store) = store();
        let plan = explain_query_plan(&store.connection().unwrap(), STREAM_SESSIONS_SNAPSHOT_SQL);
        assert!(
            !plan.to_uppercase().contains("TEMP B-TREE"),
            "expected no temp B-tree for the ORDER BY now that durable_sessions_last_seen_idx \
             exists; got plan:\n{plan}"
        );
        assert!(
            plan.contains("durable_sessions_last_seen_idx"),
            "expected the planner to name the new index in its plan; got plan:\n{plan}"
        );

        // Self-check: with the index physically removed, the identical query
        // must regress to a temp B-tree. This proves the assertions above
        // would actually catch the "index exists but isn't chosen" failure
        // mode, rather than passing vacuously (e.g. because the table is
        // empty in this test).
        store
            .connection()
            .unwrap()
            .execute_batch("DROP INDEX durable_sessions_last_seen_idx;")
            .unwrap();
        let plan_without_index =
            explain_query_plan(&store.connection().unwrap(), STREAM_SESSIONS_SNAPSHOT_SQL);
        assert!(
            plan_without_index.to_uppercase().contains("TEMP B-TREE"),
            "sanity check failed: expected a temp B-tree once the index is removed -- this \
             test cannot be trusted to detect the regression it exists to catch; got plan:\n\
             {plan_without_index}"
        );
    }

    #[test]
    fn stream_sessions_row_order_is_unchanged_by_the_last_seen_index() {
        // Issue #168's index must serve the existing `ORDER BY
        // d.last_seen_at_ms DESC, d.session_key` without changing what it
        // returns. `stream_sessions`'s own doc comment calls this ordering
        // load-bearing: a `durable_sessions` row with no matching current
        // snapshot is an invariant violation that must surface as a loud
        // per-key error in this exact walk order, not be silently reordered
        // away. This proves the real `StoredSession` key sequence
        // `stream_sessions` returns is identical whether
        // `durable_sessions_last_seen_idx` physically exists or not,
        // including under `last_seen_at_ms` ties where only `session_key`
        // breaks the tie.
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap().max(1);

        // Four groups of three sessions sharing one `last_seen_at_ms` each,
        // so most of the expected order is decided by the `session_key`
        // tie-break rather than by insertion or wall-clock order.
        let mut forced: Vec<(String, i64)> = Vec::new();
        for group in 0..4i64 {
            let shared_ms = 1_700_000_000_000 + group * 1_000_000;
            for member in 0..3 {
                let id = format!("order-{group}-{member}");
                let fixture = rich_session(&id);
                let path = Path::new(&id).with_extension("jsonl");
                let stored = store.observe(&path, &fixture, generation).unwrap();
                forced.push((stored.key, shared_ms));
            }
        }
        {
            let connection = store.connection().unwrap();
            for (key, ms) in &forced {
                connection
                    .execute(
                        "UPDATE durable_sessions SET last_seen_at_ms = ?2 WHERE session_key = ?1",
                        params![key, ms],
                    )
                    .unwrap();
            }
        }

        let mut expected = forced.clone();
        expected.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let expected_keys: Vec<String> = expected.into_iter().map(|(key, _)| key).collect();
        assert_eq!(
            expected_keys.len(),
            12,
            "twelve sessions across four tied groups"
        );

        let mut with_index = Vec::new();
        store
            .stream_sessions(|session| with_index.push(session.key.clone()))
            .unwrap();
        assert_eq!(
            with_index, expected_keys,
            "order with the index present must match last_seen_at_ms DESC, session_key"
        );

        store
            .connection()
            .unwrap()
            .execute_batch("DROP INDEX durable_sessions_last_seen_idx;")
            .unwrap();

        let mut without_index = Vec::new();
        store
            .stream_sessions(|session| without_index.push(session.key.clone()))
            .unwrap();
        assert_eq!(
            without_index, expected_keys,
            "order without the index must be unchanged -- same ORDER BY, just served by a temp \
             B-tree instead of the index"
        );
        assert_eq!(
            with_index, without_index,
            "the index must not change stream_sessions's row order"
        );
    }

    #[test]
    fn v3_migration_backfills_facts_from_snapshots() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            store
                .observe(
                    Path::new("backfill.jsonl"),
                    &rich_session("backfill"),
                    generation,
                )
                .unwrap();
        }
        // Rewind to schema v2: drop the fact and rollup tables, the ledger
        // flag, and the cache-creation column, and the version marker —
        // exactly what a store written by a release before #107 and #42
        // looks like (a genuine v2 database predates all of them).
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "DROP TABLE durable_tool_events;
                     DROP TABLE durable_finding_events;
                     DROP TABLE rollup_token_totals;
                     DROP TABLE rollup_tool_metrics;
                     DROP TABLE rollup_mutation_chains;
                     ALTER TABLE durable_sessions DROP COLUMN ledger_dirty;
                     ALTER TABLE durable_token_events DROP COLUMN cache_creation_input_tokens;
                     INSERT INTO history_meta(key, value) VALUES('schema_version', '2')
                       ON CONFLICT(key) DO UPDATE SET value = '2';
                     DROP TABLE offline_cases; DROP TABLE offline_experiments; DROP TABLE workflow_finding_lifecycle; DROP TABLE curated_cases; DROP TABLE curated_changes; PRAGMA user_version = 2;",
                )
                .unwrap();
        }
        let store = HistoryStore::open(&path).unwrap();
        let fixture = rich_session("backfill");
        let key = crate::model::storage_id_for_session(&codex_provider_id(), "backfill");
        let windows: Vec<RangeWindow> = vec![(None, None)];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = &fixture.range_totals_multi(&windows)[0];
        let actual = from_ledger[0].get(&key).expect("backfilled facts present");
        assert_eq!(&actual.tool_metrics, &expected.tool_metrics);
        assert_eq!(
            actual.optimization_findings_count,
            expected.optimization_findings_count
        );
        assert_eq!(&actual.optimization_summary, &expected.optimization_summary);
    }

    /// Builds a session whose only activity is the same `(turn, target)`
    /// mutation chain firing twice, at `first_at` and `second_at` — the
    /// minimal fixture for proving the rollup read path never double-counts
    /// or under-counts a chain that straddles a bucket boundary.
    fn mutation_pair_session(id: &str, first_at: &str, second_at: &str) -> Session {
        use crate::model::ToolKind;
        let mut fixture = session(id, 10);
        fixture.tool_observations = vec![
            tool(
                first_at,
                ToolKind::Mutation,
                ToolOutcome::Success,
                Some("gpt-a"),
                Some("t1"),
                Some("hash-x"),
            ),
            tool(
                second_at,
                ToolKind::Mutation,
                ToolOutcome::Success,
                Some("gpt-a"),
                Some("t1"),
                Some("hash-x"),
            ),
        ];
        fixture.last_event_at = timestamp(second_at);
        fixture
    }

    /// Asserts the ledger matches the in-memory oracle for every window,
    /// including windows with no data in range (the ledger must omit them).
    fn assert_ledger_matches_oracle_tool_metrics(
        store: &HistoryStore,
        key: &str,
        fixture: &Session,
        windows: &[RangeWindow],
    ) {
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key.to_owned()), windows)
            .unwrap();
        let expected = fixture.range_totals_multi(windows);
        for (window_index, expected_range) in expected.iter().enumerate() {
            let actual = from_ledger[window_index].get(key);
            if crate::commands::range_has_data(expected_range) {
                let actual = actual
                    .unwrap_or_else(|| panic!("ledger omitted data for window {window_index}"));
                assert_eq!(
                    &actual.tool_metrics, &expected_range.tool_metrics,
                    "tool_metrics window {window_index}"
                );
            } else {
                assert!(
                    actual.is_none(),
                    "ledger had extra data for window {window_index}"
                );
            }
        }
    }

    #[test]
    fn mutation_chain_straddling_an_hour_bucket_matches_oracle() {
        let (_directory, store) = store();
        // The chain's two mutations land in adjacent hour buckets (00 and
        // 01), thirty seconds either side of the boundary.
        let fixture = mutation_pair_session(
            "hour-straddle",
            "2026-01-01T00:59:30Z",
            "2026-01-01T01:00:30Z",
        );
        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe(Path::new("hour-straddle.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            // Whole range: one chain, two events -> a retry, not two one-shots.
            (None, None),
            // Both hour buckets, hour-aligned: same expectation via rollups.
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-01T02:00:00Z")),
            // Only the first bucket: a single one-shot mutation.
            (
                bound("2026-01-01T00:00:00Z"),
                bound("2026-01-01T00:59:59.999Z"),
            ),
            // Only the second bucket: a single one-shot mutation.
            (
                bound("2026-01-01T01:00:00Z"),
                bound("2026-01-01T01:59:59.999Z"),
            ),
            // Sub-hour window straddling the exact boundary (no full bucket
            // at all — served entirely from an exact event read).
            (bound("2026-01-01T00:59:00Z"), bound("2026-01-01T01:01:00Z")),
        ];
        assert_ledger_matches_oracle_tool_metrics(&store, &key, &fixture, &windows);
    }

    #[test]
    fn mutation_chain_straddling_a_day_boundary_matches_oracle() {
        let (_directory, store) = store();
        // The chain's two mutations land on either side of midnight.
        let fixture = mutation_pair_session(
            "day-straddle",
            "2026-01-01T23:59:30Z",
            "2026-01-02T00:00:30Z",
        );
        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe(Path::new("day-straddle.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            (None, None),
            // Both days, day-aligned (also hour-aligned): one retried chain.
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-03T00:00:00Z")),
            // Day one only: a single one-shot mutation.
            (
                bound("2026-01-01T00:00:00Z"),
                bound("2026-01-01T23:59:59.999Z"),
            ),
            // Day two only: a single one-shot mutation.
            (bound("2026-01-02T00:00:00Z"), None),
        ];
        assert_ledger_matches_oracle_tool_metrics(&store, &key, &fixture, &windows);
    }

    #[test]
    fn v4_migration_rebuilds_rollups_from_existing_facts_without_reparsing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let fixture = rich_session("rollup-rebuild");
        let key;
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            key = store
                .observe(Path::new("rollup-rebuild.jsonl"), &fixture, generation)
                .unwrap()
                .key;
        }
        // Rewind to schema v3: drop only the rollup tables, keeping the
        // normalized fact tables the migration must rebuild them from —
        // exactly what an existing v0.8.4 store looks like.
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "DROP TABLE rollup_token_totals;
                     DROP TABLE rollup_tool_metrics;
                     DROP TABLE rollup_mutation_chains;
                     INSERT INTO history_meta(key, value) VALUES('schema_version', '3')
                       ON CONFLICT(key) DO UPDATE SET value = '3';
                     DROP TABLE offline_cases; DROP TABLE offline_experiments; DROP TABLE workflow_finding_lifecycle; DROP TABLE curated_cases; DROP TABLE curated_changes; PRAGMA user_version = 3;",
                )
                .unwrap();
        }
        let store = HistoryStore::open(&path).unwrap();
        let connection = store.connection().unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let rollup_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM rollup_token_totals", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(rollup_rows > 0, "migration should have populated rollups");
        drop(connection);

        let bound = |value: &str| Some(timestamp(value));
        let windows: Vec<RangeWindow> = vec![
            (None, None),
            (bound("2026-01-01T00:00:00Z"), bound("2026-01-02T00:00:00Z")),
            (bound("2026-01-02T00:00:01Z"), None),
        ];
        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let expected = fixture.range_totals_multi(&windows);
        for (window_index, expected_range) in expected.iter().enumerate() {
            let actual = from_ledger[window_index].get(&key);
            if crate::commands::range_has_data(expected_range) {
                let actual = actual.expect("rebuilt rollups should cover this window");
                assert_eq!(
                    &actual.tokens, &expected_range.tokens,
                    "window {window_index}"
                );
                assert_eq!(
                    &actual.buckets, &expected_range.buckets,
                    "window {window_index}"
                );
                assert_eq!(
                    &actual.tool_metrics, &expected_range.tool_metrics,
                    "window {window_index}"
                );
            } else {
                assert!(actual.is_none(), "window {window_index}");
            }
        }
    }

    #[test]
    fn migrates_schema_v1_request_evidence_forward() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(V1_MINIMAL_SCHEMA_SQL).unwrap();
        drop(connection);

        let store = HistoryStore::open(&path).unwrap();
        let connection = store.connection().unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let request_column_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('durable_token_events') WHERE name = 'request_input_tokens'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(request_column_count, 1);
        let cache_creation_column_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('durable_token_events') WHERE name = 'cache_creation_input_tokens'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cache_creation_column_count, 1);
    }

    #[test]
    fn cache_creation_tokens_round_trip_through_durable_store() {
        // New rows written to a normal (not migrated-from-legacy) store must
        // actually round-trip the cache-creation dimension end to end, not
        // just carry the column.
        let (_directory, store) = store();
        let fixture = rich_session("cache-creation-roundtrip");
        let expected_cache_creation: u64 = fixture
            .tokens_history
            .iter()
            .map(|event| event.delta.cache_creation_input_tokens)
            .sum();
        assert!(
            expected_cache_creation > 0,
            "fixture must exercise the cache-creation dimension"
        );
        let generation = store.begin_scan().unwrap().max(1);
        let observed = store
            .observe(
                Path::new("cache-creation-roundtrip.jsonl"),
                &fixture,
                generation,
            )
            .unwrap();
        let windows: Vec<RangeWindow> = vec![(None, None)];
        let totals = store
            .range_totals_multi(std::slice::from_ref(&observed.key), &windows)
            .unwrap();
        assert_eq!(
            totals[0][&observed.key].tokens.cache_creation_input_tokens,
            expected_cache_creation
        );
    }

    fn project_test_git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn project_test_repository() -> tempfile::TempDir {
        let directory = tempdir().unwrap();
        project_test_git(directory.path(), &["init", "--quiet"]);
        project_test_git(directory.path(), &["config", "user.name", "Synthetic Test"]);
        project_test_git(
            directory.path(),
            &["config", "user.email", "synthetic@example.invalid"],
        );
        project_test_git(directory.path(), &["config", "commit.gpgsign", "false"]);
        directory
    }

    #[test]
    fn observe_persists_project_identity_and_reuses_it_when_the_directory_is_unchanged() {
        let repo = project_test_repository();
        let (_directory, store) = store();
        let mut fixture = session("project-thread", 10);
        fixture.working_directory = Some(repo.path().to_str().unwrap().to_string());
        let generation = store.begin_scan().unwrap();
        let first = store
            .observe(Path::new("project.jsonl"), &fixture, generation)
            .unwrap();
        assert_eq!(
            first.session.project_provenance,
            Some(crate::project_identity::ProjectProvenance::RepositoryRoot)
        );
        assert!(first.session.project_key.is_some());

        // The repository is removed before the second observe: if identity
        // were recomputed from disk it would fall back to a path identity
        // (a different provenance). Getting `RepositoryRoot` back proves the
        // durable value was reused rather than re-probed.
        drop(repo);
        append_event(&mut fixture, 5, "2026-01-01T00:00:02Z");
        let second = store
            .observe(Path::new("project.jsonl"), &fixture, generation)
            .unwrap();
        assert_eq!(second.session.project_key, first.session.project_key);
        assert_eq!(
            second.session.project_provenance,
            Some(crate::project_identity::ProjectProvenance::RepositoryRoot)
        );
    }

    #[test]
    fn observe_recomputes_project_identity_after_a_working_directory_change() {
        let repo_a = project_test_repository();
        let repo_b = project_test_repository();
        let (_directory, store) = store();
        let mut fixture = session("project-move", 10);
        fixture.working_directory = Some(repo_a.path().to_str().unwrap().to_string());
        let generation = store.begin_scan().unwrap();
        let first = store
            .observe(Path::new("project-move.jsonl"), &fixture, generation)
            .unwrap();

        fixture.working_directory = Some(repo_b.path().to_str().unwrap().to_string());
        append_event(&mut fixture, 5, "2026-01-01T00:00:02Z");
        let second = store
            .observe(Path::new("project-move.jsonl"), &fixture, generation)
            .unwrap();
        assert_ne!(second.session.project_key, first.session.project_key);
    }

    #[test]
    fn sessions_without_a_working_directory_have_no_project_identity() {
        let (_directory, store) = store();
        let fixture = session("no-cwd", 10);
        assert!(fixture.working_directory.is_none());
        let generation = store.begin_scan().unwrap();
        let observed = store
            .observe(Path::new("no-cwd.jsonl"), &fixture, generation)
            .unwrap();
        assert!(observed.session.project_key.is_none());
        assert!(observed.session.project_label.is_none());
        assert!(observed.session.project_provenance.is_none());
    }

    #[test]
    fn v5_migration_backfills_project_identity_from_existing_snapshots() {
        let repo = project_test_repository();
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let fixture = {
            let mut fixture = session("project-backfill", 10);
            fixture.working_directory = Some(repo.path().to_str().unwrap().to_string());
            fixture
        };
        let key;
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            key = store
                .observe(Path::new("project-backfill.jsonl"), &fixture, generation)
                .unwrap()
                .key;
        }
        // Rewind to schema v5: an existing pre-#41 store has no project
        // identity backfilled yet and no override tables. Clearing the
        // column *values* (rather than dropping and recreating the table,
        // which would fight the other tables' foreign keys into it) models
        // the same pre-migration state the real v5->v6 step must repair.
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "UPDATE durable_sessions SET
                       project_key = NULL, project_label = NULL,
                       project_provenance = NULL, project_source_directory = NULL;
                     DROP TABLE IF EXISTS project_overrides;
                     DROP TABLE IF EXISTS project_session_overrides;
                     INSERT INTO history_meta(key, value) VALUES('schema_version', '5')
                       ON CONFLICT(key) DO UPDATE SET value = '5';
                     DROP TABLE offline_cases; DROP TABLE offline_experiments; DROP TABLE workflow_finding_lifecycle; DROP TABLE curated_cases; DROP TABLE curated_changes; PRAGMA user_version = 5;",
                )
                .unwrap();
        }
        let store = HistoryStore::open(&path).unwrap();
        let connection = store.connection().unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let (project_key, project_label, provenance): (Option<String>, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT project_key, project_label, project_provenance FROM durable_sessions WHERE session_key = ?1",
                [key.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(project_key.is_some());
        assert!(project_label.is_some());
        assert_eq!(provenance.as_deref(), Some("repository_root"));
        drop(connection);

        let loaded = store.load_one(&key).unwrap();
        assert_eq!(loaded.session.project_key, project_key);
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn performance_v5_migration_backfill_4000_sessions_120_directories() {
        // Deliberately non-existent working directories: `resolve_directory`
        // fails `canonicalize` immediately and falls through to the
        // `fallback_path_identity` tier without a real `gix::discover` walk.
        // This isolates and measures the cost this PR actually adds inside
        // the migration's write transaction — per-session SQL point
        // queries/updates plus the directory-cache bookkeeping — separate
        // from Git discovery cost, which is capped at one probe per distinct
        // directory and is the same cost `resolve_working_directories`
        // already pays interactively today (measured elsewhere at 124
        // distinct directories for 4,083 sessions on a real corpus). Total
        // real-world backfill time is this measurement plus that many
        // `gix::discover` calls, not multiplied by session count.
        const SESSIONS: usize = 4_000;
        const DIRECTORIES: usize = 120;

        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            for index in 0..SESSIONS {
                let mut fixture = session(&format!("perf-{index}"), 10);
                fixture.working_directory = Some(format!(
                    "/synthetic/does-not-exist/project-{}",
                    index % DIRECTORIES
                ));
                store
                    .observe(
                        Path::new(&format!("perf-{index}.jsonl")),
                        &fixture,
                        generation,
                    )
                    .unwrap();
            }
        }
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "UPDATE durable_sessions SET
                       project_key = NULL, project_label = NULL,
                       project_provenance = NULL, project_source_directory = NULL;
                     DROP TABLE IF EXISTS project_overrides;
                     DROP TABLE IF EXISTS project_session_overrides;
                     INSERT INTO history_meta(key, value) VALUES('schema_version', '5')
                       ON CONFLICT(key) DO UPDATE SET value = '5';
                     DROP TABLE offline_cases; DROP TABLE offline_experiments; DROP TABLE workflow_finding_lifecycle; DROP TABLE curated_cases; DROP TABLE curated_changes; PRAGMA user_version = 5;",
                )
                .unwrap();
        }

        let started = std::time::Instant::now();
        let store = HistoryStore::open(&path).unwrap();
        let elapsed = started.elapsed();
        eprintln!(
            "v5->v6 migration backfill: {SESSIONS} sessions across {DIRECTORIES} distinct \
             (non-existent, no Git discovery) directories in {elapsed:?}"
        );

        let count: i64 = store
            .connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM durable_sessions WHERE project_key IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, SESSIONS as i64);
    }

    #[test]
    fn set_project_alias_overrides_the_label_and_is_reversible() {
        let (_directory, store) = store();
        store
            .set_project_alias("repo:abc", Some("Renamed"))
            .unwrap();
        let overrides = store.list_project_overrides().unwrap();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].display_label.as_deref(), Some("Renamed"));
        assert_eq!(overrides[0].canonical_project_key, None);

        // Clearing the alias (None) removes the now-empty override row.
        store.set_project_alias("repo:abc", None).unwrap();
        assert!(store.list_project_overrides().unwrap().is_empty());
    }

    #[test]
    fn merge_project_redirects_and_rejects_cycles() {
        let (_directory, store) = store();
        store.merge_project("repo:a", "repo:b").unwrap();
        let overrides: HashMap<_, _> = store
            .list_project_overrides()
            .unwrap()
            .into_iter()
            .map(|row| (row.project_key.clone(), row))
            .collect();
        assert_eq!(
            resolve_canonical_project_key(&overrides, "repo:a"),
            "repo:b"
        );

        // Merging b back into a would create a cycle and must be rejected.
        assert!(store.merge_project("repo:b", "repo:a").is_err());
        // Merging a key into itself is always rejected.
        assert!(store.merge_project("repo:c", "repo:c").is_err());

        // Unmerge reverses the redirect (the "split" undo for a merge).
        store.unmerge_project("repo:a").unwrap();
        assert!(store.list_project_overrides().unwrap().is_empty());
    }

    #[test]
    fn merge_preserves_an_existing_alias_and_alias_preserves_an_existing_merge() {
        let (_directory, store) = store();
        store.set_project_alias("repo:a", Some("Alpha")).unwrap();
        store.merge_project("repo:a", "repo:b").unwrap();
        let overrides = store.list_project_overrides().unwrap();
        let row = overrides
            .iter()
            .find(|row| row.project_key == "repo:a")
            .unwrap();
        assert_eq!(row.display_label.as_deref(), Some("Alpha"));
        assert_eq!(row.canonical_project_key.as_deref(), Some("repo:b"));

        store.set_project_alias("repo:a", Some("Alpha 2")).unwrap();
        let overrides = store.list_project_overrides().unwrap();
        let row = overrides
            .iter()
            .find(|row| row.project_key == "repo:a")
            .unwrap();
        assert_eq!(row.display_label.as_deref(), Some("Alpha 2"));
        assert_eq!(row.canonical_project_key.as_deref(), Some("repo:b"));
    }

    #[test]
    fn reassign_session_project_splits_a_session_and_is_reversible() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let observed = store
            .observe(Path::new("split.jsonl"), &session("split", 10), generation)
            .unwrap();

        let manual_key = store.reassign_session_project(&observed.key, None).unwrap();
        assert!(manual_key.starts_with("manual:"));
        let overrides = store.list_session_project_overrides().unwrap();
        assert_eq!(overrides.get(&observed.key), Some(&manual_key));

        store
            .reassign_session_project(&observed.key, Some("repo:other"))
            .unwrap();
        let overrides = store.list_session_project_overrides().unwrap();
        assert_eq!(
            overrides.get(&observed.key),
            Some(&"repo:other".to_string())
        );

        store.clear_session_project_override(&observed.key).unwrap();
        assert!(store.list_session_project_overrides().unwrap().is_empty());
    }

    #[test]
    fn reassign_session_project_rejects_an_unknown_session() {
        let (_directory, store) = store();
        assert!(store
            .reassign_session_project("does-not-exist", Some("repo:x"))
            .is_err());
    }

    /// The backfill migration's whole reason for grouping by directory
    /// first (rather than resolving every session independently) is to
    /// avoid thousands of Git/filesystem probes on a real corpus. This
    /// proves the cache actually delivers that: a counting stand-in for the
    /// expensive `resolve_directory` tier, called through the same
    /// `resolve_with_directory_cache` the real backfill uses, must be
    /// invoked exactly once per distinct working directory no matter how
    /// many sessions share it — and never at all for a session with none.
    #[test]
    fn resolving_many_sessions_probes_each_distinct_directory_at_most_once() {
        use std::cell::RefCell;

        let probe_calls: RefCell<HashMap<String, u32>> = RefCell::new(HashMap::new());
        let resolve = |directory: &str, _home: Option<&Path>| {
            *probe_calls
                .borrow_mut()
                .entry(directory.to_string())
                .or_insert(0) += 1;
            crate::project_identity::DirectoryResolution {
                resolved: PathBuf::from(directory),
                identity: Some(crate::project_identity::ProjectIdentity {
                    project_key: format!("repo:{directory}"),
                    label: directory.to_string(),
                    provenance: crate::project_identity::ProjectProvenance::RepositoryRoot,
                }),
            }
        };

        // Ten sessions, only two distinct working directories, plus one
        // session with none at all.
        let sessions: [(Option<&str>, &str); 10] = [
            (Some("/repo/alpha"), "a1.jsonl"),
            (Some("/repo/alpha"), "a2.jsonl"),
            (Some("/repo/beta"), "b1.jsonl"),
            (Some("/repo/alpha"), "a3.jsonl"),
            (Some("/repo/beta"), "b2.jsonl"),
            (Some("/repo/alpha"), "a4.jsonl"),
            (None, "no-cwd.jsonl"),
            (Some("/repo/beta"), "b3.jsonl"),
            (Some("/repo/alpha"), "a5.jsonl"),
            (Some("/repo/beta"), "b4.jsonl"),
        ];

        let mut cache: HashMap<String, crate::project_identity::DirectoryResolution> =
            HashMap::new();
        for (working_directory, file_path) in sessions {
            let identity = resolve_with_directory_cache(
                working_directory,
                &codex_provider_id(),
                file_path,
                None,
                &mut cache,
                resolve,
            );
            assert_eq!(identity.is_some(), working_directory.is_some());
        }

        let counts = probe_calls.borrow();
        assert_eq!(counts.get("/repo/alpha"), Some(&1));
        assert_eq!(counts.get("/repo/beta"), Some(&1));
        assert_eq!(
            counts.len(),
            2,
            "a session with no working directory must never reach the resolver"
        );
    }

    fn append_event(session: &mut Session, input: u64, at: &str) {
        let delta = totals(input);
        let point = TokenHistoryPoint {
            timestamp: timestamp(at),
            model: Some("gpt-test".into()),
            service_tier: None,
            request_input_tokens: Some(delta.input_tokens),
            total_tokens: session.tokens_total.total_tokens + delta.total_tokens,
            delta: delta.clone(),
        };
        session.tokens_total += &delta;
        session.last_event_at = point.timestamp;
        session.tokens_history.push(point);
    }

    #[test]
    fn gemini_message_revisions_replace_dated_facts_and_rollups() {
        use std::io::Write;

        let (directory, store) = store();
        let (_legacy_directory, legacy_store) = self::store();
        let path = directory.path().join("session-gemini-revisions.jsonl");
        let older_copy = directory.path().join("older-copy.jsonl");
        let initial = concat!(
            "{\"sessionId\":\"gemini-revisions\",\"startTime\":\"2026-01-01T22:15:00Z\"}\n",
            "{\"id\":\"u1\",\"type\":\"user\",\"timestamp\":\"2026-01-01T22:16:00Z\",\"content\":\"First prompt\"}\n",
            "{\"id\":\"g1\",\"type\":\"gemini\",\"timestamp\":\"2026-01-01T22:30:00Z\",\"tokens\":{\"input\":0,\"output\":0}}\n",
            "{\"id\":\"u2\",\"type\":\"user\",\"timestamp\":\"2026-01-01T23:01:00Z\",\"content\":\"Second prompt\"}\n",
            "{\"id\":\"g2\",\"type\":\"gemini\",\"timestamp\":\"2026-01-01T23:15:00Z\",\"model\":\"gemini-2.5-flash\",\"tokens\":{\"input\":13,\"output\":4}}\n",
            "{\"id\":\"u3\",\"type\":\"user\",\"timestamp\":\"2026-01-02T00:01:00Z\",\"content\":\"Third prompt\"}\n",
            "{\"id\":\"g3\",\"type\":\"gemini\",\"timestamp\":\"2026-01-02T00:15:00Z\",\"model\":\"gemini-2.5-flash\",\"tokens\":{\"input\":6,\"output\":1}}\n",
            "{\"id\":\"u4\",\"type\":\"user\",\"timestamp\":\"2026-01-02T00:16:00Z\",\"content\":\"Waiting for the next reply\"}\n",
        );
        let first_usage = r#"{"id":"g1","type":"gemini","timestamp":"2026-01-01T22:30:00Z","model":"gemini-2.5-flash","tokens":{"input":25,"output":8,"cached":5,"thoughts":3}}"#;
        let revised_usage = r#"{"id":"g1","type":"gemini","timestamp":"2026-01-01T22:30:00Z","model":"gemini-2.5-pro","tokens":{"input":18,"output":2,"cached":4,"thoughts":1}}"#;
        let repeat_without_usage =
            r#"{"id":"g1","type":"gemini","timestamp":"2026-01-01T22:30:00Z","tokens":null}"#;
        std::fs::write(&path, initial).unwrap();
        std::fs::write(&older_copy, initial).unwrap();
        let generation = store.begin_scan().unwrap();
        let legacy_generation = legacy_store.begin_scan().unwrap();
        let mut parser = crate::gemini_parser::GeminiSessionParser::new(path.clone());
        assert!(parser.parse_to_end().unwrap());
        let original = parser.session.as_ref().unwrap();
        assert_eq!(original.tokens_total.total_tokens, 24);
        let key = store.observe(&path, original, generation).unwrap().key;
        let mut legacy = original.clone();
        legacy.gemini_source = None;
        let legacy_key = legacy_store
            .observe(&path, &legacy, legacy_generation)
            .unwrap()
            .key;
        assert_eq!(legacy_key, key);

        let append = |records: &[&str]| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            for record in records {
                writeln!(file, "{record}").unwrap();
            }
        };
        append(&[first_usage, first_usage]);
        assert!(parser.parse_to_end().unwrap());
        let first_update = parser.session.as_ref().unwrap();
        assert_eq!(first_update.tokens_total.total_tokens, 60);
        assert_eq!(first_update.turns[0].tokens.total_tokens, 36);
        assert_eq!(first_update.tokens_history.len(), 3);
        assert_eq!(
            store.observe(&path, first_update, generation).unwrap().key,
            key
        );

        append(&[revised_usage, revised_usage, repeat_without_usage]);
        assert!(parser.parse_to_end().unwrap());
        let corrected = parser.session.as_ref().unwrap();
        let full = crate::gemini_parser::parse_file(&path).unwrap().unwrap();
        assert_eq!(full.tokens_total, corrected.tokens_total);
        assert_eq!(full.tokens_history, corrected.tokens_history);
        assert_eq!(full.tokens_by_model, corrected.tokens_by_model);
        assert_eq!(corrected.tokens_total.total_tokens, 45);
        assert_eq!(corrected.tokens_total.cached_input_tokens, 4);
        assert_eq!(corrected.tokens_total.reasoning_output_tokens, 1);
        assert_eq!(corrected.tokens_by_model["gemini-2.5-pro"].total_tokens, 21);
        assert_eq!(
            corrected.tokens_by_model["gemini-2.5-flash"].total_tokens,
            24
        );
        assert_eq!(corrected.turns[0].tokens.total_tokens, 21);
        assert_eq!(corrected.turns[0].model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(
            corrected.turns[3].status,
            crate::model::TurnStatus::InProgress
        );
        assert_eq!(corrected.turns[3].tokens.total_tokens, 0);
        assert_eq!(corrected.total_turns, 3);
        assert_eq!(corrected.latest_context_tokens, Some(7));
        assert_eq!(corrected.tokens_history[0].request_input_tokens, Some(18));
        assert_eq!(
            corrected.tokens_history[0].timestamp,
            timestamp("2026-01-01T22:30:00Z")
        );
        assert_eq!(
            corrected
                .tokens_history
                .iter()
                .map(|event| event.total_tokens)
                .collect::<Vec<_>>(),
            vec![21, 38, 45]
        );
        let rebuilt = store.observe_bulk(&path, &full, generation).unwrap();
        assert_eq!(rebuilt.stored.key, key);
        assert!(rebuilt.rollups_deferred);
        store.rebuild_rollups_if_stale().unwrap();
        let upgraded = legacy_store
            .observe(&path, &full, legacy_generation)
            .unwrap();
        assert_eq!(upgraded.key, key);

        let old = crate::gemini_parser::parse_file(&older_copy)
            .unwrap()
            .unwrap();
        let stale = store.observe(&older_copy, &old, generation).unwrap();
        assert_eq!(stale.key, key);
        assert_eq!(stale.session.tokens_total, corrected.tokens_total);

        let windows = [
            (
                Some(timestamp("2026-01-01T22:25:00Z")),
                Some(timestamp("2026-01-02T00:20:00Z")),
            ),
            (
                Some(timestamp("2026-01-01T22:30:00Z")),
                Some(timestamp("2026-01-01T22:30:00Z")),
            ),
            (Some(timestamp("2026-01-02T00:00:00Z")), None),
            (None, None),
        ];
        let expected = full.range_totals_multi(&windows);
        for store in [&store, &legacy_store] {
            assert_eq!(store.session_keys().unwrap(), vec![key.clone()]);
            assert_eq!(store.stats().unwrap().token_events, 3);
            let actual = store
                .range_totals_multi(std::slice::from_ref(&key), &windows)
                .unwrap();
            for (actual, expected) in actual.iter().zip(&expected) {
                assert_eq!(actual[&key].tokens, expected.tokens);
                assert_eq!(actual[&key].buckets, expected.buckets);
            }
        }
        assert_eq!(expected[0].tokens.total_tokens, 45);
        assert_eq!(expected[1].tokens.total_tokens, 21);
        assert_eq!(expected[2].tokens.total_tokens, 7);

        // A different session artifact can reuse the same id and turn header.
        // Its differing raw prefix cannot authorize edits to archived facts.
        let unrelated = directory.path().join("divergent-copy.jsonl");
        std::fs::write(&unrelated, initial.replace("\"input\":13", "\"input\":80")).unwrap();
        let divergent = crate::gemini_parser::parse_file(&unrelated)
            .unwrap()
            .unwrap();
        let collision = store.observe(&unrelated, &divergent, generation).unwrap();
        assert_ne!(collision.key, key);
        assert_eq!(
            store
                .load_one(&key)
                .unwrap()
                .session
                .tokens_total
                .total_tokens,
            45
        );

        // An explicit zero usage object supersedes a positive observation,
        // removing the corresponding raw event and its model/hour rollup.
        append(&[
            r#"{"id":"g1","type":"gemini","timestamp":"2026-01-01T22:30:00Z","tokens":{"input":0,"output":0,"cached":0,"thoughts":0}}"#,
        ]);
        assert!(parser.parse_to_end().unwrap());
        let zeroed = parser.session.as_ref().unwrap();
        assert_eq!(zeroed.tokens_total.total_tokens, 24);
        assert_eq!(zeroed.tokens_history.len(), 2);
        let saved = store.observe(&path, zeroed, generation).unwrap();
        assert_eq!(saved.key, key);
        assert_eq!(saved.session.tokens_total, zeroed.tokens_total);
        assert_eq!(
            store
                .range_totals_multi(std::slice::from_ref(&key), &windows)
                .unwrap()[0][&key]
                .tokens,
            zeroed.tokens_total
        );
    }

    #[test]
    fn move_and_copy_reconcile_to_one_session_with_multiple_locations() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let first = store
            .observe(Path::new("one.jsonl"), &session("thread", 10), generation)
            .unwrap();
        let second = store
            .observe(Path::new("two.jsonl"), &session("thread", 10), generation)
            .unwrap();
        assert_eq!(first.key, second.key);
        assert_eq!(store.load_sessions().unwrap().len(), 1);
        assert_eq!(second.locations.len(), 2);
        assert!(second.available);
        assert_eq!(store.stats().unwrap().token_events, 1);
    }

    #[test]
    fn unchanged_observe_keeps_snapshot_and_normalized_event_counts() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let parsed = session("thread", 10);
        store
            .observe(Path::new("unchanged.jsonl"), &parsed, generation)
            .unwrap();
        let before = store.stats().unwrap();
        store
            .observe(Path::new("unchanged.jsonl"), &parsed, generation)
            .unwrap();
        assert_eq!(store.stats().unwrap(), before);
        let connection = store.connection().unwrap();
        let snapshots: i64 = connection
            .query_row("SELECT COUNT(*) FROM session_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(snapshots, 1);
    }

    #[test]
    fn older_copy_cannot_regress_a_newer_shared_lineage_snapshot() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let old = session("thread", 10);
        let mut newer = old.clone();
        append_event(&mut newer, 20, "2026-01-01T00:00:02Z");

        store
            .observe(Path::new("newer.jsonl"), &newer, generation)
            .unwrap();
        store
            .observe(Path::new("older-copy.jsonl"), &old, generation)
            .unwrap();

        let stored = store.load_sessions().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].session.tokens_history.len(), 2);
        assert_eq!(store.stats().unwrap().token_events, 2);
        let connection = store.connection().unwrap();
        let snapshots: i64 = connection
            .query_row("SELECT COUNT(*) FROM session_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(snapshots, 1);
    }

    #[test]
    fn same_first_event_with_divergent_later_events_is_a_collision() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut original = session("same-provider-id", 10);
        append_event(&mut original, 20, "2026-01-01T00:00:02Z");
        let mut divergent = session("same-provider-id", 10);
        append_event(&mut divergent, 99, "2026-01-01T00:00:02Z");

        let first = store
            .observe(Path::new("original.jsonl"), &original, generation)
            .unwrap();
        let second = store
            .observe(Path::new("divergent.jsonl"), &divergent, generation)
            .unwrap();
        assert_ne!(first.key, second.key);
        let sessions = store.load_sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|session| session.collision));
    }

    #[test]
    fn first_turn_arriving_after_token_event_reuses_same_source_ledger_identity() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let initial = session("late-turn", 1_000_000);
        let original = store
            .observe(Path::new("late-turn.jsonl"), &initial, generation)
            .unwrap();
        let copy = store
            .observe(Path::new("stale-copy.jsonl"), &initial, generation)
            .unwrap();
        assert_eq!(copy.key, original.key);
        let old_fingerprint = first_event_fingerprint(&initial);

        let mut continued = initial.clone();
        continued.turns.push(TurnInfo {
            turn_id: "first-task".into(),
            index: 1,
            started_at: Some(timestamp("2026-01-01T00:00:02Z")),
            ..TurnInfo::default()
        });
        continued.total_turns = 1;
        append_event(&mut continued, 20, "2026-01-01T00:00:03Z");
        assert_ne!(first_event_fingerprint(&continued), old_fingerprint);
        let after = store
            .observe(Path::new("late-turn.jsonl"), &continued, generation)
            .unwrap();
        {
            let connection = store.connection().unwrap();
            let stale_copy_artifact_fingerprint: String = connection
                .query_row(
                    "SELECT a.first_event_fingerprint FROM source_locations l
                     JOIN source_artifacts a USING(artifact_key) WHERE l.path = ?1",
                    [source_path_key(Path::new("stale-copy.jsonl"))],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                stale_copy_artifact_fingerprint,
                first_event_fingerprint(&continued)
            );
        }
        let stale_rescan = store
            .observe(Path::new("stale-copy.jsonl"), &initial, generation)
            .unwrap();

        assert_eq!(after.key, original.key);
        assert_eq!(stale_rescan.key, original.key);
        assert_eq!(store.session_keys().unwrap(), vec![original.key.clone()]);
        assert_eq!(store.stats().unwrap().token_events, 2);
        let ranges = store
            .range_totals_multi(&store.session_keys().unwrap(), &[(None, None)])
            .unwrap();
        let provider_total: u64 = ranges[0]
            .values()
            .map(|range| range.tokens.total_tokens)
            .sum();
        assert_eq!(provider_total, continued.tokens_total.total_tokens);

        let connection = store.connection().unwrap();
        for path in ["late-turn.jsonl", "stale-copy.jsonl"] {
            let (location_key, artifact_key, artifact_fingerprint): (String, String, String) =
                connection
                    .query_row(
                        "SELECT l.session_key, a.session_key, a.first_event_fingerprint
                         FROM source_locations l JOIN source_artifacts a USING(artifact_key)
                         WHERE l.path = ?1",
                        [source_path_key(Path::new(path))],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
            assert_eq!(location_key, original.key);
            assert_eq!(artifact_key, original.key);
            assert_eq!(artifact_fingerprint, first_event_fingerprint(&continued));
        }
        drop(connection);
        let stored = store.load_sessions().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].session.turns.len(), 1);
        assert_eq!(stored[0].session.tokens_history.len(), 2);
    }

    #[test]
    fn late_first_turn_does_not_merge_a_replaced_or_truncated_source() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut original = session("reused-id", 10);
        append_event(&mut original, 20, "2026-01-01T00:00:03Z");
        let first = store
            .observe(Path::new("reused.jsonl"), &original, generation)
            .unwrap();

        let mut replacement = session("reused-id", 10);
        replacement.turns.push(TurnInfo {
            turn_id: "new-first-task".into(),
            index: 1,
            ..TurnInfo::default()
        });
        replacement.total_turns = 1;
        let second = store
            .observe(Path::new("reused.jsonl"), &replacement, generation)
            .unwrap();
        assert_ne!(first.key, second.key, "a truncated source is a replacement");

        let mut changed_first = session("reused-id", 99);
        changed_first.turns = replacement.turns;
        changed_first.total_turns = 1;
        let third = store
            .observe(Path::new("reused.jsonl"), &changed_first, generation)
            .unwrap();
        assert_ne!(
            second.key, third.key,
            "a different first token is a collision"
        );
        assert_eq!(store.session_keys().unwrap().len(), 3);
    }

    #[test]
    fn distinct_first_turn_collisions_keep_separate_artifact_owners() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut alpha = session("shared-provider-id", 10);
        alpha.turns.push(TurnInfo {
            turn_id: "alpha".into(),
            index: 1,
            ..TurnInfo::default()
        });
        alpha.total_turns = 1;
        let mut beta = alpha.clone();
        beta.turns[0].turn_id = "beta".into();
        let first = store
            .observe(Path::new("alpha.jsonl"), &alpha, generation)
            .unwrap();
        let second = store
            .observe(Path::new("beta.jsonl"), &beta, generation)
            .unwrap();
        let mut gamma = alpha.clone();
        gamma.turns[0].turn_id = "gamma".into();
        let third = store
            .observe(Path::new("gamma.jsonl"), &gamma, generation)
            .unwrap();
        assert_ne!(third.key, first.key);
        assert_ne!(third.key, second.key);
        assert_eq!(
            store
                .observe(Path::new("gamma-copy.jsonl"), &gamma, generation)
                .unwrap()
                .key,
            third.key
        );
        assert_ne!(first.key, second.key);
        assert_eq!(
            store
                .observe(Path::new("beta.jsonl"), &beta, generation)
                .unwrap()
                .key,
            second.key
        );
        let keys = store.session_keys().unwrap();
        assert_eq!(keys.len(), 3);
        let ranges = store.range_totals_multi(&keys, &[(None, None)]).unwrap();
        assert_eq!(
            ranges[0]
                .values()
                .map(|range| range.tokens.total_tokens)
                .sum::<u64>(),
            3 * alpha.tokens_total.total_tokens
        );
        let connection = store.connection().unwrap();
        for (path, key, expected_fingerprint) in [
            ("alpha.jsonl", &first.key, first_event_fingerprint(&alpha)),
            ("beta.jsonl", &second.key, first_event_fingerprint(&beta)),
            ("gamma.jsonl", &third.key, first_event_fingerprint(&gamma)),
        ] {
            let (location_key, artifact_key, artifact_fingerprint): (String, String, String) =
                connection
                    .query_row(
                        "SELECT l.session_key, a.session_key, a.first_event_fingerprint
                         FROM source_locations l JOIN source_artifacts a USING(artifact_key)
                         WHERE l.path = ?1",
                        [source_path_key(Path::new(path))],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
            assert_eq!(location_key, *key);
            assert_eq!(artifact_key, *key);
            assert_eq!(artifact_fingerprint, expected_fingerprint);
        }
        drop(connection);
        let in_window = (
            timestamp("2026-01-01T00:00:00Z").timestamp_millis(),
            timestamp("2026-01-01T01:00:00Z").timestamp_millis(),
        );
        let control = QueryControl::with_timeout(Duration::from_secs(3));
        assert!(
            !store
                .has_ambiguous_accounting_identity(&keys, in_window.0, in_window.1, &control)
                .unwrap(),
            "present collisions are separately accounted"
        );

        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "UPDATE durable_sessions SET lifecycle = 'superseded' WHERE session_key = ?1",
                    [&first.key],
                )
                .unwrap();
        }
        assert!(
            store
                .has_ambiguous_accounting_identity(&keys, in_window.0, in_window.1, &control)
                .unwrap(),
            "the same event under a superseded sibling is ambiguous"
        );
        assert!(
            !store
                .has_ambiguous_accounting_identity(
                    &keys,
                    timestamp("2026-01-02T00:00:00Z").timestamp_millis(),
                    timestamp("2026-01-02T01:00:00Z").timestamp_millis(),
                    &control,
                )
                .unwrap(),
            "a disjoint window is not contaminated"
        );

        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "UPDATE durable_sessions SET lifecycle = 'present' WHERE session_key = ?1",
                    [&first.key],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE source_artifacts SET session_key = ?1 WHERE session_key = ?2",
                    params![first.key, second.key],
                )
                .unwrap();
        }
        assert!(
            store
                .has_ambiguous_accounting_identity(&keys, in_window.0, in_window.1, &control)
                .unwrap(),
            "a mismatched source/artifact binding fails closed"
        );
    }

    #[test]
    fn identity_proof_exhaustion_is_unavailable_instead_of_clean() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut first_session = session("proof-cap", 10);
        first_session.turns.push(TurnInfo {
            turn_id: "first".into(),
            ..TurnInfo::default()
        });
        let mut second_session = first_session.clone();
        second_session.turns[0].turn_id = "second".into();
        let first = store
            .observe(Path::new("proof-first.jsonl"), &first_session, generation)
            .unwrap();
        let second = store
            .observe(Path::new("proof-second.jsonl"), &second_session, generation)
            .unwrap();
        {
            let mut connection = store.connection().unwrap();
            let transaction = connection.transaction().unwrap();
            transaction
                .execute(
                    "UPDATE durable_sessions SET lifecycle = 'superseded' WHERE session_key = ?1",
                    [&first.key],
                )
                .unwrap();
            transaction.execute(
                "UPDATE durable_token_events SET event_key = 'different-event' WHERE session_key = ?1",
                [&second.key],
            ).unwrap();
            let event_at = timestamp("2026-01-01T00:00:01Z").timestamp_millis();
            for index in 0..4096 {
                transaction.execute(
                    "INSERT INTO durable_token_events(session_key,event_key,event_index,timestamp_ms,
                     cumulative_total_tokens,input_tokens,cached_input_tokens,output_tokens,
                     reasoning_output_tokens,total_tokens)
                     VALUES(?1,?2,?3,?4,0,0,0,0,0,0)",
                    params![first.key, format!("unmatched-{index}"), index + 1, event_at],
                ).unwrap();
            }
            transaction.commit().unwrap();
        }
        let keys = vec![first.key, second.key];
        let control = QueryControl::with_timeout(Duration::from_secs(3));
        assert!(
            store
                .has_ambiguous_accounting_identity(
                    &keys,
                    timestamp("2026-01-01T00:00:00Z").timestamp_millis(),
                    timestamp("2026-01-01T01:00:00Z").timestamp_millis(),
                    &control,
                )
                .is_err(),
            "the event scan cap must not return a clean proof"
        );
    }

    #[test]
    fn unrelated_bad_bindings_do_not_exhaust_selected_identity_proof() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let first = store
            .observe(
                Path::new("unrelated-one.jsonl"),
                &session("unrelated-one", 10),
                generation,
            )
            .unwrap();
        let second = store
            .observe(
                Path::new("unrelated-two.jsonl"),
                &session("unrelated-two", 10),
                generation,
            )
            .unwrap();
        let selected = store
            .observe(
                Path::new("selected.jsonl"),
                &session("selected", 10),
                generation,
            )
            .unwrap();
        {
            let mut connection = store.connection().unwrap();
            let artifact: String = connection
                .query_row(
                    "SELECT artifact_key FROM source_locations WHERE session_key = ?1",
                    [&second.key],
                    |row| row.get(0),
                )
                .unwrap();
            let transaction = connection.transaction().unwrap();
            for index in 0..4100 {
                transaction.execute(
                    "INSERT INTO source_locations(path,artifact_key,session_key,present,first_seen_at_ms,last_seen_at_ms,seen_generation)
                     VALUES(?1,?2,?3,0,0,0,0)",
                    params![format!("unrelated-{index}.jsonl"), artifact, first.key],
                ).unwrap();
            }
            transaction.commit().unwrap();
        }
        let control = QueryControl::with_timeout(Duration::from_secs(3));
        assert!(!store
            .has_ambiguous_accounting_identity(
                &[selected.key],
                timestamp("2026-01-01T00:00:00Z").timestamp_millis(),
                timestamp("2026-01-01T01:00:00Z").timestamp_millis(),
                &control,
            )
            .unwrap());
    }

    #[test]
    fn legacy_claude_subagent_rename_reconciles_by_parent_and_lineage() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut original = session("old-file-stem", 10);
        original.harness = claude_code_provider_id();
        original.source = Some("subagent".into());
        original.subagent_id_is_path_fallback = true;
        original.parent_thread_id = Some("parent-session".into());
        original.storage_id =
            crate::model::storage_id_for_claude_subagent("parent-session", "old-file-stem");
        let mut renamed = original.clone();
        renamed.id = "new-file-stem".into();
        renamed.storage_id =
            crate::model::storage_id_for_claude_subagent("parent-session", "new-file-stem");

        let first = store
            .observe(
                Path::new("agent-old-file-stem.jsonl"),
                &original,
                generation,
            )
            .unwrap();
        let second = store
            .observe(Path::new("agent-new-file-stem.jsonl"), &renamed, generation)
            .unwrap();
        assert_eq!(first.key, second.key);
        assert_eq!(store.load_sessions().unwrap().len(), 1);
        assert_eq!(second.locations.len(), 2);
    }

    #[test]
    fn provider_identified_claude_subagents_do_not_merge_by_lineage() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut first = session("provider-agent-a", 10);
        first.harness = claude_code_provider_id();
        first.source = Some("subagent".into());
        first.parent_thread_id = Some("parent-session".into());
        first.storage_id =
            crate::model::storage_id_for_claude_subagent("parent-session", "provider-agent-a");
        let mut second = first.clone();
        second.id = "provider-agent-b".into();
        second.storage_id =
            crate::model::storage_id_for_claude_subagent("parent-session", "provider-agent-b");

        let first = store
            .observe(Path::new("agent-a.jsonl"), &first, generation)
            .unwrap();
        let second = store
            .observe(Path::new("agent-b.jsonl"), &second, generation)
            .unwrap();

        assert_ne!(first.key, second.key);
        assert_eq!(store.load_sessions().unwrap().len(), 2);
    }

    #[test]
    fn missing_source_retains_session_and_it_reconnects_when_unchanged() {
        let (_directory, store) = store();
        let first_generation = store.begin_scan().unwrap();
        let observed = store
            .observe(
                Path::new("missing.jsonl"),
                &session("thread", 10),
                first_generation,
            )
            .unwrap();
        assert!(store
            .mark_path_missing(Path::new("missing.jsonl"))
            .unwrap()
            .is_some());
        let archived = store.load_sessions().unwrap();
        assert_eq!(archived.len(), 1);
        assert!(!archived[0].available);

        let second_generation = store.begin_scan().unwrap();
        let returned = store
            .observe(
                Path::new("missing.jsonl"),
                &session("thread", 10),
                second_generation,
            )
            .unwrap();
        assert_eq!(returned.key, observed.key);
        assert!(returned.available);
        assert_eq!(store.stats().unwrap().token_events, 1);
    }

    #[test]
    fn normalized_source_location_key_matches_verbatim_and_separator_variants() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        store
            .observe(
                Path::new(r"\\?\C:\sessions\thread.jsonl"),
                &session("thread", 10),
                generation,
            )
            .unwrap();
        let marked = store
            .mark_path_missing(Path::new("C:/sessions/thread.jsonl"))
            .unwrap()
            .expect("normalized path should resolve the stored location");
        assert!(!marked.available);
    }

    #[test]
    fn in_place_replacement_returns_displaced_session_with_updated_availability() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let (first, displaced) = store
            .observe_with_displaced(Path::new("same.jsonl"), &session("thread", 10), generation)
            .unwrap();
        assert!(displaced.is_none());

        let (_, displaced) = store
            .observe_with_displaced(Path::new("same.jsonl"), &session("thread", 99), generation)
            .unwrap();
        let displaced = displaced.expect("replacement should report prior logical session");
        assert_eq!(displaced.key, first.key);
        assert!(!displaced.available);
    }

    #[test]
    fn metadata_snapshot_survives_when_source_is_missing() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let observed = store
            .observe(Path::new("named.jsonl"), &session("thread", 10), generation)
            .unwrap();
        let mut renamed = observed.session;
        renamed.thread_name = Some("Remembered name".into());
        store.update_snapshot(&renamed).unwrap();
        store.mark_path_missing(Path::new("named.jsonl")).unwrap();

        let restored = store.load_sessions().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored[0].session.thread_name.as_deref(),
            Some("Remembered name")
        );
        assert!(!restored[0].available);
    }

    #[test]
    fn appended_snapshot_replaces_the_previous_materialization() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        store
            .observe(
                Path::new("append.jsonl"),
                &session("thread", 10),
                generation,
            )
            .unwrap();
        let mut appended = session("thread", 10);
        appended.tokens_history.push(TokenHistoryPoint {
            timestamp: timestamp("2026-01-01T00:00:02Z"),
            model: Some("gpt-test".into()),
            service_tier: Some("fast".into()),
            request_input_tokens: Some(20),
            total_tokens: totals(30).total_tokens,
            delta: totals(20),
        });
        appended.tokens_total = totals(30);
        store
            .observe(Path::new("append.jsonl"), &appended, generation)
            .unwrap();
        store
            .observe(Path::new("append.jsonl"), &appended, generation)
            .unwrap();
        assert_eq!(store.stats().unwrap().token_events, 2);

        let connection = store.connection().unwrap();
        let snapshot_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM session_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(snapshot_count, 1);
        let current_version: i64 = connection
            .query_row(
                "SELECT current_snapshot_version FROM durable_sessions",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(current_version, 2);
        drop(connection);
        assert_eq!(
            store.load_sessions().unwrap()[0]
                .session
                .tokens_history
                .len(),
            2
        );
    }

    #[test]
    fn moved_provisional_session_requires_matching_start_metadata() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut provisional = session("reused-provider-id", 10);
        provisional.tokens_history.clear();
        provisional.tokens_total = TokenTotals::default();
        provisional.last_event_at = provisional.started_at;

        let original = store
            .observe(Path::new("old-location.jsonl"), &provisional, generation)
            .unwrap();
        let mut reused = session("reused-provider-id", 20);
        reused.started_at = timestamp("2026-02-01T00:00:00Z");
        let replacement = store
            .observe(Path::new("new-location.jsonl"), &reused, generation)
            .unwrap();

        assert_ne!(original.key, replacement.key);
        assert_eq!(store.load_sessions().unwrap().len(), 2);
    }

    #[test]
    fn moved_provisional_session_finalizes_when_start_metadata_matches() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let mut provisional = session("moved-provider-id", 10);
        provisional.tokens_history.clear();
        provisional.tokens_total = TokenTotals::default();
        provisional.last_event_at = provisional.started_at;

        let original = store
            .observe(Path::new("old-location.jsonl"), &provisional, generation)
            .unwrap();
        let finalized = store
            .observe(
                Path::new("new-location.jsonl"),
                &session("moved-provider-id", 10),
                generation,
            )
            .unwrap();

        assert_eq!(original.key, finalized.key);
        assert_eq!(store.load_sessions().unwrap().len(), 1);
        assert_eq!(finalized.locations.len(), 2);
    }

    #[test]
    fn last_only_provisional_requires_a_matching_prefix_before_finalization() {
        let parse = |last: i64, finish: bool| {
            let mut parser = crate::parser::SessionParser::new("synthetic.jsonl".into(), false);
            parser.apply_line(r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"provisional","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
            parser.apply_line(r#"{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"model":"gpt-test","turn_id":"turn"}}"#).unwrap();
            let count = |n| serde_json::json!({"input_tokens":n,"total_tokens":n});
            parser.apply_line(&serde_json::json!({"timestamp":"2026-01-01T00:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":count(last)}}}).to_string()).unwrap();
            if finish {
                parser.apply_line(&serde_json::json!({"timestamp":"2026-01-01T00:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":count(1),"total_token_usage":count(last+1)}}}).to_string()).unwrap();
            }
            parser.session.unwrap()
        };
        for path in ["first.jsonl", "moved.jsonl"] {
            for first_usage in [3, 9] {
                let (_directory, store) = store();
                let generation = store.begin_scan().unwrap();
                let initial = store
                    .observe(Path::new("first.jsonl"), &parse(3, false), generation)
                    .unwrap();
                let observed = store
                    .observe(Path::new(path), &parse(first_usage, true), generation)
                    .unwrap();
                if first_usage == 3 && path == "moved.jsonl" {
                    let stale = store
                        .observe(Path::new("first.jsonl"), &parse(3, false), generation)
                        .unwrap();
                    assert_eq!(stale.key, initial.key);
                    assert_eq!(stale.session.tokens_total.total_tokens, 4);
                    assert_eq!(store.session_keys().unwrap().len(), 1);
                }
                if first_usage != 3 {
                    assert!(
                        observed.collision,
                        "last-only tokens prove the sibling has usage"
                    );
                }
                let connection = store.connection().unwrap();
                for table in ["durable_token_events", "rollup_token_totals"] {
                    let sum = |key: &str| {
                        connection
                            .query_row(
                                &format!(
                                    "SELECT SUM(total_tokens) FROM {table} WHERE session_key=?1"
                                ),
                                [key],
                                |row| row.get::<_, i64>(0),
                            )
                            .unwrap()
                    };
                    assert_eq!(sum(&observed.key), first_usage + 1, "{table} at {path}");
                    if first_usage != 3 {
                        assert_eq!(sum(&initial.key), 3);
                    }
                }
                assert_eq!(initial.key == observed.key, first_usage == 3, "{path}");
            }
        }
    }

    #[test]
    fn v16_repair_preserves_identity_and_waits_for_source_to_correct_usage() {
        let (directory, store) = store();
        let path = directory.path().join("history.sqlite3");
        let generation = store.begin_scan().unwrap();
        let mut original = session("v16-reparse", 3);
        original.tokens_history[0].model = None;
        append_event(&mut original, 2, "2026-01-01T00:00:02Z");
        let mut corrected = original.clone();
        corrected.tokens_history[0].model = Some("unknown".into());
        let pre_model = original.tokens_history[0].delta.clone();
        original.tokens_history[1].delta += &pre_model;
        for (index, point) in original.tokens_history.iter().enumerate() {
            corrected.legacy_token_deltas.insert(
                index,
                Some(crate::model::LegacyTokenDelta {
                    model_was_missing: point.model.is_none(),
                    delta: point.delta.clone(),
                }),
            );
        }
        let key = store
            .observe(Path::new("old.jsonl"), &original, generation)
            .unwrap()
            .key;
        let fingerprint = first_event_fingerprint(&original);
        assert_eq!(first_event_fingerprint(&corrected), fingerprint);
        {
            let connection = store.connection().unwrap();
            connection
                .execute_batch(
                    "UPDATE session_snapshots SET format_version=1;
                UPDATE rollup_token_totals SET total_tokens=900;
                PRAGMA user_version=16;",
                )
                .unwrap();
        }
        drop(store);
        let store = HistoryStore::open(&path).unwrap();
        assert_eq!(
            store.dirty_session_keys().unwrap(),
            std::slice::from_ref(&key)
        );
        let rows: i64 = store
            .connection()
            .unwrap()
            .query_row(
                "SELECT SUM(total_tokens) FROM rollup_token_totals",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rows as u64,
            original
                .tokens_history
                .iter()
                .map(|point| point.delta.total_tokens)
                .sum::<u64>()
        );
        // Observing an older source copy must not clear the unavailable state.
        let mut short = corrected.clone();
        short.tokens_history.truncate(1);
        short.legacy_token_deltas.remove(&1);
        short.last_event_at = short.tokens_history[0].timestamp;
        store
            .observe(Path::new("short.jsonl"), &short, generation)
            .unwrap();
        assert_eq!(
            store.dirty_session_keys().unwrap(),
            std::slice::from_ref(&key)
        );
        let stored = store
            .observe(Path::new("old.jsonl"), &corrected, generation)
            .unwrap();
        assert_eq!(stored.key, key);
        assert!(store.dirty_session_keys().unwrap().is_empty());
        assert_eq!(store.session_keys().unwrap(), std::slice::from_ref(&key));
        let result = store
            .range_totals_multi(std::slice::from_ref(&key), &[(None, None)])
            .unwrap();
        assert_eq!(result[0][&key].tokens, corrected.tokens_total);
        store
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO purged_sessions VALUES(?1,?1,?2,0)",
                params![key, fingerprint],
            )
            .unwrap();
        assert!(store
            .observe(Path::new("copy.jsonl"), &corrected, generation)
            .unwrap_err()
            .is::<PurgedSource>());
    }

    #[test]
    fn v18_repairs_proven_retained_plateaus_and_reconciles_a_returning_source() {
        fn transcript(id: &str, append: bool) -> Session {
            use serde_json::json;
            let mut parser = crate::parser::SessionParser::new("synthetic.jsonl".into(), false);
            let mut line = |at, kind, payload| {
                parser.apply_line(&json!({
                "timestamp": format!("2026-01-01T00:00:{at:02}Z"), "type": kind, "payload": payload,
            }).to_string()).unwrap()
            };
            line(
                0,
                "session_meta",
                json!({"id":id,"timestamp":"2026-01-01T00:00:00Z"}),
            );
            line(
                1,
                "event_msg",
                json!({"type":"task_started","turn_id":"turn"}),
            );
            line(
                2,
                "turn_context",
                json!({"turn_id":"turn","model":"gpt-test"}),
            );
            let usage = |n: i64| {
                json!({"input_tokens":8*n,"cached_input_tokens":2*n,
                "cache_write_input_tokens":n,"output_tokens":2*n,"reasoning_output_tokens":n,
                "total_tokens":10*n})
            };
            let mut counts = vec![(3, 10, 10), (4, 10, 10), (5, 15, 5)];
            if append {
                counts.push((6, 18, 3));
            }
            for (at, cumulative, last) in counts {
                line(
                    at,
                    "event_msg",
                    json!({"type":"token_count","info":{
                    "total_token_usage":usage(cumulative), "last_token_usage":usage(last)}}),
                );
            }
            line(
                7,
                "event_msg",
                json!({"type":"task_complete","turn_id":"turn"}),
            );
            parser.session.unwrap()
        }
        let (directory, store) = store();
        let path = directory.path().join("history.sqlite3");
        let generation = store.begin_scan().unwrap();
        let mut keys = Vec::new();
        for id in [
            "verified",
            "bad-fact",
            "bad-owner",
            "mixed-tool",
            "mixed-finding",
        ] {
            let mut old = transcript(id, false);
            old.tokens_history = legacy_token_events(&old).map(Cow::into_owned).collect();
            let mut repeated = old.tokens_history[1].delta.clone();
            // The old parser retained the repeated cache-write count too.
            repeated.cache_creation_input_tokens =
                old.tokens_history[0].delta.cache_creation_input_tokens;
            old.tokens_history[1].delta = repeated.clone();
            old.legacy_token_deltas.clear();
            *old.tokens_by_model.get_mut("gpt-test").unwrap() += &repeated;
            old.turns[0].tokens += &repeated;
            crate::telemetry::refresh_session(&mut old);
            let file = Path::new(id);
            keys.push(store.observe(file, &old, generation).unwrap().key);
            store.mark_path_missing(file).unwrap();
        }
        let [good, inconsistent, bad_owner, mixed_tool, mixed_finding] = keys.as_slice() else {
            unreachable!()
        };
        let fact_keys = |store: &HistoryStore, key: &str| -> Vec<String> {
            let connection = store.connection().unwrap();
            let mut query=connection.prepare("SELECT event_key FROM durable_token_events WHERE session_key=?1 ORDER BY event_index").unwrap();
            query
                .query_map([key], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let identities_before = fact_keys(&store, good);
        {
            let c = store.connection().unwrap();
            c.execute("UPDATE durable_token_events SET cumulative_total_tokens=cumulative_total_tokens+1 WHERE session_key=?1 AND event_index=1",[inconsistent]).unwrap();
            c.execute("UPDATE source_artifacts SET first_event_fingerprint='wrong-owner' WHERE session_key=?1",[bad_owner]).unwrap();
            c.execute("INSERT INTO durable_tool_events(session_key,timestamp_ms,kind,outcome,output_bytes) VALUES(?1,0,'read','success',0)",[mixed_tool]).unwrap();
            c.execute("INSERT INTO durable_finding_events(session_key,timestamp_ms,rule_id,severity,avoidable_calls) VALUES(?1,0,'synthetic','low',1)",[mixed_finding]).unwrap();
            // Historical serializers could omit zero-length telemetry arrays.
            c.execute("UPDATE session_snapshots SET session_json=CAST(json_remove(CAST(session_json AS TEXT),'$.tool_observations','$.optimization_findings') AS BLOB) WHERE session_key=?1",[good]).unwrap();
            c.execute_batch("UPDATE durable_sessions SET ledger_dirty=1; UPDATE session_snapshots SET format_version=1;
                UPDATE history_meta SET value='17' WHERE key='schema_version'; PRAGMA user_version=17;").unwrap();
        }
        drop(store);
        let store = HistoryStore::open(&path).unwrap();
        let dirty: BTreeSet<_> = store.dirty_session_keys().unwrap().into_iter().collect();
        assert_eq!(
            dirty,
            BTreeSet::from([
                inconsistent.clone(),
                bad_owner.clone(),
                mixed_tool.clone(),
                mixed_finding.clone()
            ])
        );
        assert_eq!(fact_keys(&store, good), identities_before);
        let expected = transcript("verified", false);
        let archived = load_one(&store.connection().unwrap(), good).unwrap();
        assert_eq!(
            archived.first_event_fingerprint,
            first_event_fingerprint(&expected)
        );
        assert_eq!(archived.session.tokens_history, expected.tokens_history);
        assert_eq!(archived.session.tokens_by_model, expected.tokens_by_model);
        assert_eq!(archived.session.turns[0].tokens, expected.turns[0].tokens);
        assert_eq!(archived.session.category_totals, expected.category_totals);
        let at = expected.tokens_history[1].timestamp;
        let windows = [(None, None), (Some(at), Some(at))];
        let ranges = store
            .range_totals_multi(std::slice::from_ref(good), &windows)
            .unwrap();
        assert_eq!(ranges[0][good].tokens, expected.tokens_total);
        assert_eq!(
            ranges[1]
                .get(good)
                .map(|r| r.tokens.total_tokens)
                .unwrap_or(0),
            0
        );
        for bad in [inconsistent, bad_owner, mixed_tool, mixed_finding] {
            let stored = load_one(&store.connection().unwrap(), bad).unwrap();
            assert_eq!(stored.session.tokens_history[1].delta.total_tokens, 100);
        }
        let appended = transcript("verified", true);
        let fresh = store
            .observe(Path::new("returned.jsonl"), &appended, generation)
            .unwrap();
        assert_eq!(&fresh.key, good);
        let ranges = store
            .range_totals_multi(std::slice::from_ref(good), &[(None, None)])
            .unwrap();
        assert_eq!(ranges[0][good].tokens, appended.tokens_total);
        assert_eq!(store.session_keys().unwrap().len(), 5);
    }

    #[test]
    fn repeated_event_signature_remains_idempotent_during_append() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let original = session("duplicate-event", 10);
        store
            .observe(Path::new("duplicate-event.jsonl"), &original, generation)
            .unwrap();

        let mut appended = original.clone();
        appended
            .tokens_history
            .push(original.tokens_history[0].clone());
        let path = Path::new("duplicate-event.jsonl");
        for title in ["one", "two", "three"] {
            appended.thread_name = Some(title.into());
            let key = store.observe(path, &appended, generation).unwrap().key;
            let read = || {
                store
                    .range_totals_multi(std::slice::from_ref(&key), &[(None, None)])
                    .unwrap()[0][&key]
                    .tokens
                    .clone()
            };
            assert_eq!(read(), original.tokens_total);
        }
        store.rebuild_rollups().unwrap();
        append_event(&mut appended, 20, "2026-01-01T00:00:02Z");
        store
            .observe(Path::new("duplicate-event.jsonl"), &appended, generation)
            .unwrap();

        // The full snapshot keeps every parsed record; the normalized ledger
        // deduplicates the repeated provider event signature.
        assert_eq!(
            store.load_sessions().unwrap()[0]
                .session
                .tokens_history
                .len(),
            3
        );
        assert_eq!(store.stats().unwrap().token_events, 2);
    }

    #[test]
    fn divergent_first_event_creates_and_flags_a_collision() {
        let (_directory, store) = store();
        let generation = store.begin_scan().unwrap();
        let original = store
            .observe(
                Path::new("original.jsonl"),
                &session("same-provider-id", 10),
                generation,
            )
            .unwrap();
        let collision = store
            .observe(
                Path::new("replacement.jsonl"),
                &session("same-provider-id", 99),
                generation,
            )
            .unwrap();
        assert_ne!(original.key, collision.key);
        let sessions = store.load_sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|item| item.collision));
        assert_eq!(store.stats().unwrap().collisions, 2);
    }

    #[test]
    fn finished_scan_marks_unseen_locations_missing_without_deleting_history() {
        let (_directory, store) = store();
        let first_generation = store.begin_scan().unwrap();
        store
            .observe(
                Path::new("seen.jsonl"),
                &session("seen", 10),
                first_generation,
            )
            .unwrap();
        let gone = store
            .observe(
                Path::new("gone.jsonl"),
                &session("gone", 10),
                first_generation,
            )
            .unwrap();
        let second_generation = store.begin_scan().unwrap();
        store
            .observe(
                Path::new("seen.jsonl"),
                &session("seen", 10),
                second_generation,
            )
            .unwrap();
        // Issue #132/#140: reports exactly which session key changed, not
        // just a row count, so a caller can refresh that one session instead
        // of re-hydrating the whole corpus.
        assert_eq!(
            store.finish_scan(second_generation).unwrap(),
            vec![gone.key.clone()]
        );
        let sessions = store.load_sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.iter().filter(|item| item.available).count(), 1);
        assert_eq!(store.stats().unwrap().token_events, 2);
    }

    // -----------------------------------------------------------------
    // Structural invariants (test/ledger-structural-invariants).
    //
    // These tests are deliberately derived from the Rust types and the
    // schema itself rather than from a hand-maintained fixture list, so a
    // newly added token/tool dimension, a colliding schema version, or an
    // unbounded migration backfill fails loudly instead of quietly passing
    // CI the way the defects described in AGENTS.md's rollup-dimension
    // invariant did.
    // -----------------------------------------------------------------

    /// Every column name of `table`, read directly from SQLite rather than
    /// from any Rust-side listing, so this can never itself drift from the
    /// live schema.
    fn table_columns(connection: &Connection, table: &str) -> BTreeSet<String> {
        let mut statement = connection
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let names = statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap();
        names
            .collect::<std::result::Result<BTreeSet<_>, _>>()
            .unwrap()
    }

    #[test]
    fn token_totals_fields_have_matching_rollup_columns() {
        // Invariant 1 (highest value): every `TokenTotals` field must have a
        // same-named column on `rollup_token_totals`, or `range_totals_multi`
        // silently returns 0 for that dimension on every whole-hour bucket
        // while still reporting it correctly at the sub-hour edges — exactly
        // the `cache_creation_input_tokens` near-miss AGENTS.md documents.
        let (_directory, store) = store();
        let connection = store.connection().unwrap();

        // Populate every field explicitly so Serde includes zero-omitted dimensions
        // and the compiler requires this guard to cover future dimensions.
        let totals = TokenTotals {
            input_tokens: 4,
            cached_input_tokens: 1,
            cache_creation_input_tokens: 2,
            cache_creation_5m_input_tokens: 1,
            cache_creation_1h_input_tokens: 1,
            output_tokens: 1,
            reasoning_output_tokens: 1,
            total_tokens: 5,
        };
        let fields: BTreeSet<String> = serde_json::to_value(totals)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();

        let key_columns: BTreeSet<&str> = ["session_key", "hour_bucket", "model", "service_tier"]
            .into_iter()
            .collect();
        let rollup_dimensions: BTreeSet<String> = table_columns(&connection, "rollup_token_totals")
            .into_iter()
            .filter(|column| !key_columns.contains(column.as_str()))
            .collect();

        assert_eq!(
            fields, rollup_dimensions,
            "TokenTotals fields and rollup_token_totals's non-key columns diverged; every \
             token dimension needs a matching rollup column (AGENTS.md's ledger-rollup-\
             dimension invariant) — extend the fact table, the rollup table, the migration \
             backfill, and both the rollup write and read paths together"
        );
    }

    #[test]
    fn tool_metrics_fields_match_rollup_columns_or_documented_allowlist() {
        // Invariant 1: same idea as `token_totals_fields_have_matching_rollup_columns`,
        // but `ToolMetrics` has three fields — `mutation_targets`,
        // `one_shot_mutations`, `retry_count` — that are *deliberately* not
        // plain rollup columns. They are defined over distinct
        // `(turn_id, target)` chains (see `telemetry::mutation_chain_fields`
        // and `compute_range_totals` above); summing per-bucket values for
        // these three would double-count or miscount a chain that straddles
        // a rollup bucket boundary, so they are reconstructed at read time
        // from `rollup_mutation_chains` instead. The allowlist below exists
        // so a 15th field forces a deliberate choice — a rollup column or an
        // explicit, justified addition here — instead of silently
        // defaulting to an under-count.
        let (_directory, store) = store();
        let connection = store.connection().unwrap();

        let fields: BTreeSet<String> = serde_json::to_value(ToolMetrics::default())
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();

        let key_columns: BTreeSet<&str> = ["session_key", "hour_bucket", "model"]
            .into_iter()
            .collect();
        let rollup_columns: BTreeSet<String> = table_columns(&connection, "rollup_tool_metrics")
            .into_iter()
            .filter(|column| !key_columns.contains(column.as_str()))
            .collect();

        // Allowlist: fields reconstructed from `rollup_mutation_chains`
        // rather than stored as plain rollup columns, and why each cannot be
        // a plain summed column.
        let derived_from_mutation_chains: BTreeSet<&str> = [
            // Distinct-chain count: summing per-bucket counts would count a
            // chain once per bucket it touches instead of once overall.
            "mutation_targets",
            // Depends on a chain's *total* count across every bucket it
            // touches (a chain is "one-shot" only if it never repeats
            // anywhere) — not decidable from any single bucket's partial
            // count.
            "one_shot_mutations",
            // retries = total chain length minus one; the same
            // straddling problem as `mutation_targets` applies to the
            // per-chain lengths this is computed from.
            "retry_count",
        ]
        .into_iter()
        .collect();

        let expected_plain_columns: BTreeSet<String> = fields
            .iter()
            .filter(|field| !derived_from_mutation_chains.contains(field.as_str()))
            .cloned()
            .collect();

        assert_eq!(
            expected_plain_columns, rollup_columns,
            "ToolMetrics fields (minus the documented mutation-chain-derived allowlist) must \
             match rollup_tool_metrics's non-key columns exactly; a newly added field needs \
             either a rollup column or a deliberate, justified addition to the allowlist in \
             this test"
        );

        // Guard the allowlist itself: every allowlisted name must still be a
        // real ToolMetrics field (catches a stale/renamed entry), and must
        // NOT also have a rollup column (catches "fixing" this test by both
        // allowlisting a field and adding a column for it, which would
        // silently resurrect the double-count/miscount bug the allowlist
        // exists to prevent).
        for name in &derived_from_mutation_chains {
            assert!(
                fields.contains(*name),
                "allowlisted field {name} is not a ToolMetrics field"
            );
            assert!(
                !rollup_columns.contains(*name),
                "allowlisted field {name} unexpectedly also has a rollup_tool_metrics column; \
                 pick one derivation, not both"
            );
        }
    }

    /// Normalized DDL fingerprint of every table and index in the schema.
    /// Two migrations that both claim `SCHEMA_VERSION` but define different
    /// table shapes look identical under `PRAGMA user_version` alone; this
    /// only diverges in `sqlite_master`'s actual SQL text, which is exactly
    /// what this fingerprints.
    fn schema_fingerprint(connection: &Connection) -> String {
        let mut statement = connection
            .prepare(
                "SELECT type, name, sql FROM sqlite_master
                 WHERE sql IS NOT NULL AND type IN ('table', 'index')
                 ORDER BY type, name",
            )
            .unwrap();
        let mut lines: Vec<String> = statement
            .query_map([], |row| {
                let kind: String = row.get(0)?;
                let name: String = row.get(1)?;
                let sql: String = row.get(2)?;
                // Whitespace-normalize so incidental formatting (added blank
                // lines, re-indentation) never trips the fingerprint — only
                // an actual change to a table/index's shape should.
                let normalized_sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                Ok(format!("{kind}:{name}:{normalized_sql}"))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        lines.sort();
        lines.join("\n")
    }

    /// Committed schema fingerprint for `SCHEMA_VERSION`. Changing this
    /// value means the schema's actual shape changed — a new table, a
    /// new/renamed/retyped column, or a new index — and that change must go
    /// through a reviewed migration step (a new `if version == N` block in
    /// `migrate()`) with `SCHEMA_VERSION` bumped, never a silent edit to an
    /// existing `CREATE TABLE`/`CREATE INDEX`. Regenerate by printing
    /// `schema_fingerprint(&store.connection().unwrap())` from a fresh
    /// `HistoryStore::open` and pasting the result below.
    const EXPECTED_SCHEMA_FINGERPRINT: &str = "index:curated_cases_session_idx:CREATE INDEX curated_cases_session_idx ON curated_cases(session_key)\nindex:durable_finding_events_session_idx:CREATE INDEX durable_finding_events_session_idx ON durable_finding_events(session_key)\nindex:durable_sessions_identity_idx:CREATE INDEX durable_sessions_identity_idx ON durable_sessions(identity_key)\nindex:durable_sessions_last_seen_idx:CREATE INDEX durable_sessions_last_seen_idx ON durable_sessions(last_seen_at_ms DESC, session_key)\nindex:durable_sessions_organization_identity_idx:CREATE UNIQUE INDEX durable_sessions_organization_identity_idx ON durable_sessions(session_key,first_event_fingerprint)\nindex:durable_sessions_project_idx:CREATE INDEX durable_sessions_project_idx ON durable_sessions(project_key)\nindex:durable_token_events_session_timestamp_idx:CREATE INDEX durable_token_events_session_timestamp_idx ON durable_token_events(session_key, timestamp_ms)\nindex:durable_tool_dimension_events_session_timestamp_idx:CREATE INDEX durable_tool_dimension_events_session_timestamp_idx ON durable_tool_dimension_events(session_key, timestamp_ms)\nindex:durable_tool_events_session_timestamp_idx:CREATE INDEX durable_tool_events_session_timestamp_idx ON durable_tool_events(session_key, timestamp_ms)\nindex:offline_cases_source_idx:CREATE INDEX offline_cases_source_idx ON offline_cases(case_id)\nindex:purged_sessions_identity_idx:CREATE INDEX purged_sessions_identity_idx ON purged_sessions(identity_key, first_event_fingerprint)\nindex:rollup_mutation_chains_key_idx:CREATE UNIQUE INDEX rollup_mutation_chains_key_idx ON rollup_mutation_chains(session_key, hour_bucket, model, turn_id, target)\nindex:rollup_token_totals_key_idx:CREATE UNIQUE INDEX rollup_token_totals_key_idx ON rollup_token_totals(session_key, hour_bucket, model, service_tier)\nindex:rollup_tool_dimensions_key_idx:CREATE UNIQUE INDEX rollup_tool_dimensions_key_idx ON rollup_tool_dimensions(session_key, hour_bucket, dimension_kind, dimension_value)\nindex:rollup_tool_metrics_key_idx:CREATE UNIQUE INDEX rollup_tool_metrics_key_idx ON rollup_tool_metrics(session_key, hour_bucket, model)\nindex:source_locations_session_idx:CREATE INDEX source_locations_session_idx ON source_locations(session_key, present)\ntable:annotation_tags:CREATE TABLE annotation_tags ( session_key TEXT NOT NULL, anchor TEXT NOT NULL, label TEXT NOT NULL REFERENCES organization_tags(label) ON UPDATE CASCADE ON DELETE CASCADE, PRIMARY KEY(session_key,anchor,label), FOREIGN KEY(session_key,anchor) REFERENCES session_annotations(session_key,anchor) ON DELETE CASCADE )\ntable:curated_cases:CREATE TABLE curated_cases(id INTEGER PRIMARY KEY AUTOINCREMENT,version INTEGER NOT NULL,session_key TEXT NOT NULL,first_event_fingerprint TEXT NOT NULL,content_json TEXT NOT NULL CHECK(length(CAST(content_json AS BLOB))<=16384),content_hash TEXT NOT NULL,FOREIGN KEY(session_key,first_event_fingerprint) REFERENCES durable_sessions(session_key,first_event_fingerprint) ON UPDATE CASCADE ON DELETE CASCADE)\ntable:curated_changes:CREATE TABLE curated_changes(revision INTEGER PRIMARY KEY,case_id INTEGER NOT NULL,change TEXT NOT NULL CHECK(change IN ('added','edited','removed')),content_hash TEXT NOT NULL)\ntable:durable_finding_events:CREATE TABLE durable_finding_events ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), timestamp_ms INTEGER, rule_id TEXT NOT NULL, severity TEXT NOT NULL, avoidable_calls INTEGER NOT NULL )\ntable:durable_sessions:CREATE TABLE durable_sessions ( session_key TEXT PRIMARY KEY, identity_key TEXT NOT NULL, first_event_fingerprint TEXT NOT NULL, fingerprint_is_final INTEGER NOT NULL, collision INTEGER NOT NULL DEFAULT 0, current_snapshot_version INTEGER NOT NULL DEFAULT 0, current_snapshot_hash TEXT, created_at_ms INTEGER NOT NULL, last_seen_at_ms INTEGER NOT NULL, ledger_dirty INTEGER NOT NULL DEFAULT 0, project_key TEXT, project_label TEXT, project_provenance TEXT, project_source_directory TEXT, thread_name_overlay TEXT, thread_name_overlay_set INTEGER NOT NULL DEFAULT 0 , lifecycle TEXT NOT NULL DEFAULT 'present' CHECK(lifecycle IN ('present','retained','superseded')))\ntable:durable_token_events:CREATE TABLE durable_token_events ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), event_key TEXT NOT NULL, event_index INTEGER NOT NULL, timestamp_ms INTEGER NOT NULL, model TEXT, service_tier TEXT, request_input_tokens INTEGER, cumulative_total_tokens INTEGER NOT NULL, input_tokens INTEGER NOT NULL, cached_input_tokens INTEGER NOT NULL, cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL, reasoning_output_tokens INTEGER NOT NULL, total_tokens INTEGER NOT NULL, cache_creation_5m_input_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_1h_input_tokens INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(session_key, event_key) )\ntable:durable_tool_dimension_events:CREATE TABLE durable_tool_dimension_events ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), timestamp_ms INTEGER NOT NULL, model TEXT, dimension_kind TEXT NOT NULL, dimension_value TEXT NOT NULL, outcome TEXT NOT NULL, output_bytes INTEGER NOT NULL, duration_ms INTEGER )\ntable:durable_tool_events:CREATE TABLE durable_tool_events ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), timestamp_ms INTEGER NOT NULL, model TEXT, kind TEXT NOT NULL, outcome TEXT NOT NULL, turn_id TEXT, target TEXT, duration_ms INTEGER, output_bytes INTEGER NOT NULL, origin TEXT NOT NULL DEFAULT 'unknown' )\ntable:history_meta:CREATE TABLE history_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)\ntable:offline_cases:CREATE TABLE offline_cases(experiment_id INTEGER NOT NULL REFERENCES offline_experiments(id) ON DELETE CASCADE,case_id INTEGER NOT NULL REFERENCES curated_cases(id) ON DELETE CASCADE,input_json TEXT NOT NULL CHECK(length(CAST(input_json AS BLOB))<=16384),result_a_json TEXT CHECK(length(CAST(result_a_json AS BLOB))<=8192),result_b_json TEXT CHECK(length(CAST(result_b_json AS BLOB))<=8192),PRIMARY KEY(experiment_id,case_id))\ntable:offline_experiments:CREATE TABLE offline_experiments(id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL,manifest_json TEXT NOT NULL CHECK(length(CAST(manifest_json AS BLOB))<=65536))\ntable:organization_tags:CREATE TABLE organization_tags (label TEXT PRIMARY KEY)\ntable:project_overrides:CREATE TABLE project_overrides ( project_key TEXT PRIMARY KEY, display_label TEXT, canonical_project_key TEXT, updated_at_ms INTEGER NOT NULL )\ntable:project_session_overrides:CREATE TABLE project_session_overrides ( session_key TEXT PRIMARY KEY REFERENCES durable_sessions(session_key), project_key TEXT NOT NULL, updated_at_ms INTEGER NOT NULL )\ntable:purged_sessions:CREATE TABLE purged_sessions ( session_key TEXT NOT NULL, identity_key TEXT NOT NULL, first_event_fingerprint TEXT NOT NULL, purged_at_ms INTEGER NOT NULL, PRIMARY KEY(session_key,first_event_fingerprint) )\ntable:rollup_mutation_chains:CREATE TABLE rollup_mutation_chains ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), hour_bucket INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '', turn_id TEXT NOT NULL DEFAULT '', target TEXT NOT NULL DEFAULT '', mutation_count INTEGER NOT NULL DEFAULT 0 )\ntable:rollup_token_totals:CREATE TABLE rollup_token_totals ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), hour_bucket INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '', service_tier TEXT NOT NULL DEFAULT '', input_tokens INTEGER NOT NULL DEFAULT 0, cached_input_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, reasoning_output_tokens INTEGER NOT NULL DEFAULT 0, total_tokens INTEGER NOT NULL DEFAULT 0 , cache_creation_5m_input_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_1h_input_tokens INTEGER NOT NULL DEFAULT 0)\ntable:rollup_tool_dimensions:CREATE TABLE rollup_tool_dimensions ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), hour_bucket INTEGER NOT NULL, dimension_kind TEXT NOT NULL, dimension_value TEXT NOT NULL, calls INTEGER NOT NULL DEFAULT 0, failures INTEGER NOT NULL DEFAULT 0, output_bytes INTEGER NOT NULL DEFAULT 0, duration_ms INTEGER NOT NULL DEFAULT 0 )\ntable:rollup_tool_metrics:CREATE TABLE rollup_tool_metrics ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), hour_bucket INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '', calls INTEGER NOT NULL DEFAULT 0, reads INTEGER NOT NULL DEFAULT 0, searches INTEGER NOT NULL DEFAULT 0, mutations INTEGER NOT NULL DEFAULT 0, commands INTEGER NOT NULL DEFAULT 0, other INTEGER NOT NULL DEFAULT 0, successes INTEGER NOT NULL DEFAULT 0, failures INTEGER NOT NULL DEFAULT 0, unknown INTEGER NOT NULL DEFAULT 0, duration_ms INTEGER NOT NULL DEFAULT 0, output_bytes INTEGER NOT NULL DEFAULT 0, core_origin_calls INTEGER NOT NULL DEFAULT 0, mcp_origin_calls INTEGER NOT NULL DEFAULT 0, provider_origin_calls INTEGER NOT NULL DEFAULT 0, unknown_origin_calls INTEGER NOT NULL DEFAULT 0 )\ntable:saved_searches:CREATE TABLE saved_searches (id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL, definition_json TEXT NOT NULL)\ntable:session_annotations:CREATE TABLE session_annotations ( session_key TEXT NOT NULL, first_event_fingerprint TEXT NOT NULL, anchor TEXT NOT NULL DEFAULT '', revision INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '', outcome_label TEXT CHECK(outcome_label IS NULL OR outcome_label IN ('not_rated','accepted','rejected','unresolved')), repair_minutes INTEGER CHECK(repair_minutes IS NULL OR repair_minutes BETWEEN 0 AND 525600), first_pass_accepted INTEGER CHECK(first_pass_accepted IS NULL OR first_pass_accepted IN (0,1)), PRIMARY KEY(session_key,anchor), FOREIGN KEY(session_key,first_event_fingerprint) REFERENCES durable_sessions(session_key,first_event_fingerprint) ON UPDATE CASCADE ON DELETE CASCADE )\ntable:session_snapshots:CREATE TABLE session_snapshots ( session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), version INTEGER NOT NULL, format_version INTEGER NOT NULL, snapshot_hash TEXT NOT NULL, captured_at_ms INTEGER NOT NULL, session_json BLOB NOT NULL, PRIMARY KEY(session_key, version) )\ntable:session_summaries:CREATE TABLE session_summaries ( session_key TEXT PRIMARY KEY REFERENCES durable_sessions(session_key), summary_json BLOB NOT NULL )\ntable:source_artifacts:CREATE TABLE source_artifacts ( artifact_key TEXT PRIMARY KEY, identity_key TEXT NOT NULL, first_event_fingerprint TEXT NOT NULL, session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), created_at_ms INTEGER NOT NULL, last_seen_at_ms INTEGER NOT NULL )\ntable:source_locations:CREATE TABLE source_locations ( path TEXT PRIMARY KEY, artifact_key TEXT NOT NULL REFERENCES source_artifacts(artifact_key), session_key TEXT NOT NULL REFERENCES durable_sessions(session_key), present INTEGER NOT NULL, first_seen_at_ms INTEGER NOT NULL, last_seen_at_ms INTEGER NOT NULL, seen_generation INTEGER NOT NULL DEFAULT 0 )\ntable:sqlite_sequence:CREATE TABLE sqlite_sequence(name,seq)\ntable:workflow_finding_lifecycle:CREATE TABLE workflow_finding_lifecycle ( provider TEXT NOT NULL, project_key TEXT NOT NULL, rule_id TEXT NOT NULL, first_observed_ms INTEGER NOT NULL, last_observed_ms INTEGER NOT NULL, analyzer_version INTEGER NOT NULL, comparison_version INTEGER NOT NULL, state TEXT NOT NULL, suppressed INTEGER NOT NULL DEFAULT 0, revision INTEGER NOT NULL, PRIMARY KEY(provider,project_key,rule_id) )";

    #[test]
    fn schema_fingerprint_matches_committed_expected_value() {
        // Invariant 2: this is what actually catches two branches that both
        // bump to the same `SCHEMA_VERSION` with different table shapes —
        // `PRAGMA user_version` alone cannot tell them apart, but their DDL
        // text differs, and this fingerprints exactly that.
        let (_directory, store) = store();
        let connection = store.connection().unwrap();
        let fingerprint = schema_fingerprint(&connection);
        assert_eq!(
            fingerprint, EXPECTED_SCHEMA_FINGERPRINT,
            "the durable-ledger schema's actual shape changed without updating \
             EXPECTED_SCHEMA_FINGERPRINT. If this is a deliberate, reviewed schema change, it \
             must go through a new migration step with SCHEMA_VERSION bumped; then regenerate \
             this constant from schema_fingerprint(&store.connection().unwrap())"
        );
    }

    /// Order-insensitive structural shape of every table and index: each
    /// table becomes its columns' (name, declared type, NOT NULL, default,
    /// primary-key rank) tuples plus its foreign-key references, sorted by
    /// column name; each index becomes its normalized `CREATE INDEX` text.
    ///
    /// Deliberately *not* `schema_fingerprint`, which is order-sensitive:
    /// the fresh-database path (`migrate()`'s `version == 0` branch, whose
    /// `CREATE TABLE` lists every column inline) and the fully-migrated
    /// path (whose legacy columns arrive via `ALTER TABLE ... ADD COLUMN`
    /// and land at the end) genuinely and harmlessly declare
    /// `durable_token_events`'s columns in a different order — this
    /// codebase always addresses columns by name, never positionally, so
    /// that difference is not a real shape divergence. What *would* be a
    /// real divergence — a missing, extra, retyped, or renamed column, a
    /// changed constraint, or a missing index — still fails this check.
    fn schema_shape(connection: &Connection) -> Vec<String> {
        let mut tables: Vec<String> = {
            let mut statement = connection
                .prepare(
                    "SELECT name FROM sqlite_master
                     WHERE type = 'table' AND sql IS NOT NULL",
                )
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        tables.sort();

        let mut lines = Vec::new();
        for table in &tables {
            let mut column_statement = connection
                .prepare(&format!("PRAGMA table_info('{table}')"))
                .unwrap();
            let mut columns: Vec<String> = column_statement
                .query_map([], |row| {
                    let name: String = row.get(1)?;
                    let declared_type: String = row.get(2)?;
                    let not_null: i64 = row.get(3)?;
                    let default_value: Option<String> = row.get(4)?;
                    let primary_key_rank: i64 = row.get(5)?;
                    Ok(format!(
                        "{name}:{declared_type}:{not_null}:{}:{primary_key_rank}",
                        default_value.unwrap_or_default()
                    ))
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            columns.sort();

            let mut fk_statement = connection
                .prepare(&format!("PRAGMA foreign_key_list('{table}')"))
                .unwrap();
            let mut foreign_keys: Vec<String> = fk_statement
                .query_map([], |row| {
                    let referenced_table: String = row.get(2)?;
                    let from_column: String = row.get(3)?;
                    let to_column: String = row.get(4)?;
                    Ok(format!("{from_column}->{referenced_table}.{to_column}"))
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            foreign_keys.sort();

            lines.push(format!(
                "table:{table}:columns=[{}]:fks=[{}]",
                columns.join(","),
                foreign_keys.join(",")
            ));
        }

        let mut index_statement = connection
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'index' AND sql IS NOT NULL",
            )
            .unwrap();
        let indexes: Vec<String> = index_statement
            .query_map([], |row| {
                let name: String = row.get(0)?;
                let sql: String = row.get(1)?;
                let normalized_sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                Ok(format!("index:{name}:{normalized_sql}"))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        lines.extend(indexes);
        lines.sort();
        lines
    }

    #[test]
    fn fresh_and_fully_migrated_databases_produce_identical_schema_shapes() {
        // Invariant 2: the fresh-database path (`migrate()`'s `version == 0`
        // branch) and the fully-migrated-from-oldest path are built
        // separately in this file and have drifted before; this pins them to
        // agree on every table's columns, constraints, foreign keys, and
        // indexes (see `schema_shape` for why this is order-insensitive
        // rather than reusing the strict `schema_fingerprint`).
        let (_fresh_directory, fresh_store) = store();
        let fresh_shape = schema_shape(&fresh_store.connection().unwrap());

        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(V1_MINIMAL_SCHEMA_SQL).unwrap();
        }
        let migrated_store = HistoryStore::open(&path).unwrap();
        let migrated_shape = schema_shape(&migrated_store.connection().unwrap());

        assert_eq!(
            fresh_shape, migrated_shape,
            "the fresh-database schema and the fully-migrated-from-v1 schema must define the \
             same tables, columns, constraints, foreign keys, and indexes; a drift here means \
             the two paths built separately in this file have diverged"
        );
    }

    /// Minimal genuine schema-v1 database, matching a real pre-#107/#42/#41
    /// store. Used by `fresh_and_fully_migrated_databases_produce_identical_schema_shapes`.
    ///
    /// Matches the *original* `version == 0` shape from this file's first
    /// commit (`9e74026`, "Add durable session history and time-aware
    /// pricing") byte-for-byte in every column, foreign key, and index that
    /// commit already had — including the `durable_sessions_identity_idx`
    /// and `durable_token_events_session_timestamp_idx` indexes and the
    /// `REFERENCES durable_sessions(session_key)` foreign keys on
    /// `durable_token_events` and `session_snapshots` — so this genuinely
    /// models a real legacy database rather than the narrower, hand-typed v1
    /// stub used elsewhere in this file for column-presence-only checks
    /// (`migrates_schema_v1_request_evidence_forward`), which was never
    /// meant to be a byte-for-byte proxy for a real v1 schema and would
    /// otherwise make `fresh_and_fully_migrated_databases_produce_identical_schema_shapes`
    /// fail for a reason that isn't a real migration bug.
    const V1_MINIMAL_SCHEMA_SQL: &str = "CREATE TABLE history_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO history_meta(key, value) VALUES('schema_version', '1');
         CREATE TABLE durable_sessions (
           session_key TEXT PRIMARY KEY,
           identity_key TEXT NOT NULL,
           first_event_fingerprint TEXT NOT NULL,
           fingerprint_is_final INTEGER NOT NULL,
           collision INTEGER NOT NULL DEFAULT 0,
           current_snapshot_version INTEGER NOT NULL DEFAULT 0,
           current_snapshot_hash TEXT,
           created_at_ms INTEGER NOT NULL,
           last_seen_at_ms INTEGER NOT NULL
         );
         CREATE INDEX durable_sessions_identity_idx ON durable_sessions(identity_key);
         CREATE TABLE source_artifacts (
           artifact_key TEXT PRIMARY KEY,
           identity_key TEXT NOT NULL,
           first_event_fingerprint TEXT NOT NULL,
           session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
           created_at_ms INTEGER NOT NULL,
           last_seen_at_ms INTEGER NOT NULL
         );
         CREATE TABLE source_locations (
           path TEXT PRIMARY KEY,
           artifact_key TEXT NOT NULL REFERENCES source_artifacts(artifact_key),
           session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
           present INTEGER NOT NULL,
           first_seen_at_ms INTEGER NOT NULL,
           last_seen_at_ms INTEGER NOT NULL,
           seen_generation INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX source_locations_session_idx ON source_locations(session_key, present);
         CREATE TABLE session_snapshots (
           session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
           version INTEGER NOT NULL,
           format_version INTEGER NOT NULL,
           snapshot_hash TEXT NOT NULL,
           captured_at_ms INTEGER NOT NULL,
           session_json BLOB NOT NULL,
           PRIMARY KEY(session_key, version)
         );
         CREATE TABLE durable_token_events (
           session_key TEXT NOT NULL REFERENCES durable_sessions(session_key),
           event_key TEXT NOT NULL,
           event_index INTEGER NOT NULL,
           timestamp_ms INTEGER NOT NULL,
           model TEXT,
           service_tier TEXT,
           cumulative_total_tokens INTEGER NOT NULL,
           input_tokens INTEGER NOT NULL,
           cached_input_tokens INTEGER NOT NULL,
           output_tokens INTEGER NOT NULL,
           reasoning_output_tokens INTEGER NOT NULL,
           total_tokens INTEGER NOT NULL,
           PRIMARY KEY(session_key, event_key)
         );
         CREATE INDEX durable_token_events_session_timestamp_idx ON durable_token_events(session_key, timestamp_ms);
         PRAGMA user_version = 1;";

    /// Rewinds a freshly-created (head-schema) database down to exactly
    /// `target_version` by undoing each migration step above it in reverse —
    /// the literal inverse of the real `migrate()` SQL, so the resulting
    /// stub tracks the actual legacy shapes instead of a hand-maintained
    /// parallel fixture that could silently drift from them.
    fn rewind_database_to_version(path: &Path, target_version: i64) {
        let connection = Connection::open(path).unwrap();
        let mut version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            version, SCHEMA_VERSION,
            "rewind_database_to_version expects a head-schema database to start from"
        );
        while version > target_version {
            let sql = match version {
                19 => "ALTER TABLE durable_token_events DROP COLUMN cache_creation_5m_input_tokens;
                       ALTER TABLE durable_token_events DROP COLUMN cache_creation_1h_input_tokens;
                       ALTER TABLE rollup_token_totals DROP COLUMN cache_creation_5m_input_tokens;
                       ALTER TABLE rollup_token_totals DROP COLUMN cache_creation_1h_input_tokens;",
                18 => "", // data-only verified retained-usage repair
                17 => "", // data-only token rollup repair
                16 => "DROP TABLE offline_cases; DROP TABLE offline_experiments;",
                15 => "DROP TABLE curated_cases; DROP TABLE curated_changes; DELETE FROM history_meta WHERE key='dataset_revision';",
                14 => "ALTER TABLE session_annotations DROP COLUMN outcome_label; ALTER TABLE session_annotations DROP COLUMN repair_minutes; ALTER TABLE session_annotations DROP COLUMN first_pass_accepted;",
                13 => "DROP TABLE workflow_finding_lifecycle;",
                12 => "DROP TABLE annotation_tags; DROP TABLE session_annotations; DROP TABLE organization_tags; DROP TABLE saved_searches; DROP INDEX durable_sessions_organization_identity_idx;",
                11 => "DROP TABLE session_summaries; DROP TABLE purged_sessions; ALTER TABLE durable_sessions DROP COLUMN lifecycle; DELETE FROM history_meta WHERE key IN ('coverage_complete','retention_policy');",
                10 => {
                    "ALTER TABLE durable_sessions DROP COLUMN thread_name_overlay;
                     ALTER TABLE durable_sessions DROP COLUMN thread_name_overlay_set;"
                }
                9 => "DROP INDEX IF EXISTS durable_sessions_last_seen_idx;",
                8 => {
                    "DROP TABLE durable_tool_dimension_events;
                     DROP TABLE rollup_tool_dimensions;"
                }
                7 => {
                    "ALTER TABLE durable_tool_events DROP COLUMN origin;
                     ALTER TABLE rollup_tool_metrics DROP COLUMN core_origin_calls;
                     ALTER TABLE rollup_tool_metrics DROP COLUMN mcp_origin_calls;
                     ALTER TABLE rollup_tool_metrics DROP COLUMN provider_origin_calls;
                     ALTER TABLE rollup_tool_metrics DROP COLUMN unknown_origin_calls;"
                }
                6 => {
                    "DROP INDEX IF EXISTS durable_sessions_project_idx;
                     ALTER TABLE durable_sessions DROP COLUMN project_key;
                     ALTER TABLE durable_sessions DROP COLUMN project_label;
                     ALTER TABLE durable_sessions DROP COLUMN project_provenance;
                     ALTER TABLE durable_sessions DROP COLUMN project_source_directory;
                     DROP TABLE project_overrides;
                     DROP TABLE project_session_overrides;"
                }
                5 => {
                    "ALTER TABLE durable_token_events DROP COLUMN cache_creation_input_tokens;
                     ALTER TABLE rollup_token_totals DROP COLUMN cache_creation_input_tokens;"
                }
                4 => {
                    "DROP TABLE rollup_token_totals;
                     DROP TABLE rollup_tool_metrics;
                     DROP TABLE rollup_mutation_chains;"
                }
                3 => {
                    "DROP TABLE durable_tool_events;
                     DROP TABLE durable_finding_events;
                     ALTER TABLE durable_sessions DROP COLUMN ledger_dirty;"
                }
                2 => "ALTER TABLE durable_token_events DROP COLUMN request_input_tokens;",
                other => unreachable!("no rewind step defined for version {other}"),
            };
            connection.execute_batch(sql).unwrap();
            version -= 1;
            connection
                .execute_batch(&format!(
                    "INSERT INTO history_meta(key, value) VALUES('schema_version', '{version}')
                       ON CONFLICT(key) DO UPDATE SET value = '{version}';
                     PRAGMA user_version = {version};"
                ))
                .unwrap();
        }
    }

    #[test]
    fn migration_from_every_prior_version_reaches_schema_version_with_no_gap_or_duplicate() {
        // Invariant 2: proves migrate()'s version-by-version `if` chain has
        // no gap (every version from 1 to SCHEMA_VERSION - 1 makes forward
        // progress all the way to head) and no duplicated step (history_meta
        // ends with exactly one schema_version row, matching PRAGMA
        // user_version).
        for target_version in 1..SCHEMA_VERSION {
            let directory = tempdir().unwrap();
            let path = directory.path().join("history.sqlite3");
            {
                let _ = HistoryStore::open(&path).unwrap();
            }
            rewind_database_to_version(&path, target_version);

            let store = HistoryStore::open(&path).unwrap();
            let connection = store.connection().unwrap();
            let version: i64 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                version, SCHEMA_VERSION,
                "migrating from v{target_version} did not reach SCHEMA_VERSION (a gap in the \
                 migration chain)"
            );
            let schema_version_rows: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM history_meta WHERE key = 'schema_version'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                schema_version_rows, 1,
                "migrating from v{target_version} left {schema_version_rows} 'schema_version' \
                 rows in history_meta (expected exactly 1 — a duplicated migration step)"
            );
            let recorded_version: String = connection
                .query_row(
                    "SELECT value FROM history_meta WHERE key = 'schema_version'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(recorded_version, SCHEMA_VERSION.to_string());
        }
    }

    #[test]
    fn migration_step_count_matches_steps_migrate_actually_runs() {
        // `migration_step_count` mirrors `migrate()`'s own `if` gates purely
        // to size a progress callback's `step_total` before the first step
        // starts (#116, see its doc comment); this proves the two agree by
        // counting real "step started" events against it for every version
        // migrate() actually chains from, rather than trusting the mirrored
        // logic never drifts silently.
        let fresh_directory = tempdir().unwrap();
        let fresh_path = fresh_directory.path().join("history.sqlite3");
        let mut fresh_starts = 0u32;
        let mut fresh_totals = HashSet::new();
        let _ = HistoryStore::open_with_progress(&fresh_path, |event| {
            if event.elapsed_ms.is_none() && event.items_done.is_none() {
                fresh_starts += 1;
                fresh_totals.insert(event.step_total);
            }
        })
        .unwrap();
        assert_eq!(fresh_starts, migration_step_count(0));
        assert_eq!(fresh_totals.into_iter().collect::<Vec<_>>(), vec![1]);

        for target_version in 1..SCHEMA_VERSION {
            let directory = tempdir().unwrap();
            let path = directory.path().join("history.sqlite3");
            {
                let _ = HistoryStore::open(&path).unwrap();
            }
            rewind_database_to_version(&path, target_version);

            let mut started_steps = 0u32;
            let mut reported_totals = HashSet::new();
            let _ = HistoryStore::open_with_progress(&path, |event| {
                if event.elapsed_ms.is_none() && event.items_done.is_none() {
                    started_steps += 1;
                    reported_totals.insert(event.step_total);
                }
            })
            .unwrap();

            assert_eq!(
                started_steps,
                migration_step_count(target_version),
                "migrating from v{target_version}"
            );
            assert_eq!(
                reported_totals.into_iter().collect::<Vec<_>>(),
                vec![migration_step_count(target_version)],
                "step_total must be reported consistently for v{target_version}"
            );
        }
    }

    #[test]
    fn interrupting_migration_between_steps_resumes_cleanly_at_the_right_version() {
        // Each migration step commits its own transaction before the next
        // one starts (AGENTS.md), so a process kill between steps must never
        // re-run a completed step or leave `PRAGMA user_version` disagreeing
        // with `history_meta`. This proves it without an actual process
        // kill: rewind a fully-migrated database to v3, then unwind out of
        // `open_with_progress` immediately after its first step's
        // transaction has committed (simulating the app dying at that exact
        // instant — nothing about SQLite's durability depends on the Rust
        // call stack unwinding cleanly afterward), and confirm a fresh open
        // (as a relaunched app would perform) resumes at v4 and reaches
        // `SCHEMA_VERSION` with the same data an uninterrupted migration
        // would have produced.
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        const SESSIONS: usize = 5;
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            for index in 0..SESSIONS {
                let fixture = session(&format!("interrupt-{index}"), 100 + index as u64);
                store
                    .observe(
                        Path::new(&format!("interrupt-{index}.jsonl")),
                        &fixture,
                        generation,
                    )
                    .unwrap();
            }
        }
        rewind_database_to_version(&path, 3);

        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            HistoryStore::open_with_progress(&path, |event| {
                if event.step == "v3_to_v4_rollup_backfill" && event.elapsed_ms.is_some() {
                    panic!("simulated interruption immediately after v3->v4 commits");
                }
            })
        }));
        assert!(
            interrupted.is_err(),
            "expected the simulated interruption to unwind"
        );

        // The committed v3->v4 step must have survived the interruption on
        // its own — nothing runs after the panic to persist it.
        {
            let connection = Connection::open(&path).unwrap();
            let version: i64 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                version, 4,
                "the committed v3->v4 step should have persisted despite the interruption"
            );
        }

        let mut resumed_steps = Vec::new();
        let store = HistoryStore::open_with_progress(&path, |event| {
            if event.elapsed_ms.is_some() {
                resumed_steps.push(event.step);
            }
        })
        .unwrap();
        assert_eq!(
            resumed_steps,
            vec![
                "v4_to_v5_cache_creation_backfill",
                "v5_to_v6_project_identity_backfill",
                "v6_to_v7_tool_origin_backfill",
                "v7_to_v8_tool_dimensions_backfill",
                "v8_to_v9_last_seen_index",
                "v9_to_v10_thread_name_overlay",
                "v10_to_v11_retention",
                "v11_to_v12_organization",
                "v12_to_v13_workflow",
                "v13_to_v14_human_outcomes",
                "v14_to_v15_curated_dataset",
                "v15_to_v16_offline_comparisons",
                "v16_to_v17_token_accounting",
                "v17_to_v18_retained_token_plateaus",
                "v18_to_v19_cache_write_durations",
            ],
            "resuming must run exactly the remaining steps, never re-running v3->v4"
        );

        let connection = store.connection().unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let schema_version_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM history_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            schema_version_rows, 1,
            "resuming must not duplicate the schema_version row"
        );
        // A re-run of the v3->v4 backfill would violate
        // rollup_token_totals_key_idx on its second INSERT (no ON CONFLICT
        // clause) and this open would already have failed above; this
        // additionally proves the row counts are exactly what one pass over
        // the fixture data produces, not silently doubled some other way.
        let token_event_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM durable_token_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(token_event_rows, SESSIONS as i64);
        let rollup_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM rollup_token_totals", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rollup_rows, SESSIONS as i64);
        drop(connection);

        let loaded = store.load_sessions().unwrap();
        assert_eq!(loaded.len(), SESSIONS);
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn performance_v3_to_v6_chained_migration_large_ledger() {
        // Issue #116: the chained v3->v6 migration runs as one blocking pass
        // before any window exists, and its ~10-20s estimate was inferred
        // from #107's isolated per-step benchmarks, never measured end to
        // end on one corpus. This builds one large enough for the chain's
        // real, combined cost to show up: a handful of "hot" sessions
        // carrying a million-plus token/tool events each (driving the
        // v3->v4 rollup GROUP BY and the v4->v5 cache-creation
        // UPDATE...FROM, both full-table aggregate passes) plus thousands of
        // "cold" sessions across many distinct, deliberately non-existent
        // working directories (driving the v5->v6 project-identity
        // backfill, isolated from real Git-discovery cost exactly like the
        // #41 precedent probe above it in this file).
        const HOT_SESSIONS: usize = 20;
        const TOKEN_EVENTS: usize = 1_000_000;
        const TOOL_EVENTS: usize = 100_000;
        const COLD_SESSIONS: usize = 4_000;
        const DIRECTORIES: usize = 120;

        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let hot_keys: Vec<String> = {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            let mut keys = Vec::with_capacity(HOT_SESSIONS);
            for index in 0..HOT_SESSIONS {
                let fixture = session(&format!("hot-{index}"), 100);
                let stored = store
                    .observe(
                        Path::new(&format!("hot-{index}.jsonl")),
                        &fixture,
                        generation,
                    )
                    .unwrap();
                keys.push(stored.key);
            }
            for index in 0..COLD_SESSIONS {
                let mut fixture = session(&format!("cold-{index}"), 10);
                fixture.working_directory = Some(format!(
                    "/synthetic/does-not-exist/project-{}",
                    index % DIRECTORIES
                ));
                store
                    .observe(
                        Path::new(&format!("cold-{index}.jsonl")),
                        &fixture,
                        generation,
                    )
                    .unwrap();
            }
            keys
        };
        {
            // Bulk fixture setup, not the migration itself: a plain
            // prepared-statement loop (rather than SQL-side generation) is
            // fine here even at this row count, unlike inside the real
            // backfill, which AGENTS.md requires to stay SQL-side.
            let mut connection = Connection::open(&path).unwrap();
            let transaction = connection.transaction().unwrap();
            {
                let mut insert = transaction
                    .prepare(
                        "INSERT INTO durable_token_events(
                           session_key, event_key, event_index, timestamp_ms, model, service_tier,
                           request_input_tokens, cumulative_total_tokens, input_tokens,
                           cached_input_tokens, output_tokens, reasoning_output_tokens,
                           total_tokens, cache_creation_input_tokens)
                         VALUES (?1, ?2, ?3, ?4, 'gpt-test', NULL, 100, 1000, 100, 10, 50, 5, 150, 2)",
                    )
                    .unwrap();
                for n in 0..TOKEN_EVENTS {
                    insert
                        .execute(params![
                            hot_keys[n % HOT_SESSIONS],
                            format!("bulk-{n}"),
                            n as i64,
                            1_735_689_600_000i64 + n as i64 * 60_000,
                        ])
                        .unwrap();
                }
            }
            {
                let mut insert = transaction
                    .prepare(
                        "INSERT INTO durable_tool_events(
                           session_key, timestamp_ms, model, kind, outcome, turn_id, target,
                           duration_ms, output_bytes)
                         VALUES (?1, ?2, 'gpt-test', ?3, ?4, ?5, ?6, 120, 256)",
                    )
                    .unwrap();
                const KINDS: [&str; 4] = ["read", "search", "mutation", "command"];
                const OUTCOMES: [&str; 3] = ["success", "failure", "unknown"];
                for n in 0..TOOL_EVENTS {
                    insert
                        .execute(params![
                            hot_keys[n % HOT_SESSIONS],
                            1_735_689_600_000i64 + n as i64 * 60_000,
                            KINDS[n % KINDS.len()],
                            OUTCOMES[n % OUTCOMES.len()],
                            format!("turn-{}", n % 500),
                            format!("target-{}", n % 50),
                        ])
                        .unwrap();
                }
            }
            transaction.commit().unwrap();
        }
        rewind_database_to_version(&path, 3);

        let mut step_timings: Vec<(String, u64)> = Vec::new();
        let started = Instant::now();
        let store = HistoryStore::open_with_progress(&path, |event| {
            if let Some(elapsed_ms) = event.elapsed_ms {
                step_timings.push((event.step.to_string(), elapsed_ms));
            }
        })
        .unwrap();
        let total = started.elapsed();

        eprintln!(
            "v3->v6 chained migration over {TOKEN_EVENTS} token events / {TOOL_EVENTS} tool \
             events across {HOT_SESSIONS} sessions, plus {COLD_SESSIONS} sessions across \
             {DIRECTORIES} distinct (non-existent, no Git discovery) directories: {total:?} total"
        );
        for (step, elapsed_ms) in &step_timings {
            eprintln!("  {step}: {elapsed_ms}ms");
        }

        let connection = store.connection().unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let rollup_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM rollup_token_totals", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            rollup_rows > 0,
            "v3->v4 backfill should have populated rollups"
        );
        let projects: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM durable_sessions WHERE project_key IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(projects, COLD_SESSIONS as i64);
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_bulk_scan_write_serialization_before_and_after() {
        // Issue #132: the field regression (55s -> 142s warm scan, all of it
        // in `processing_ms`) is not in parsing — the recording shows that
        // fell to 385ms. It is that `scanner::scan_all` reads and parses in
        // parallel but every session's durable write serialized on one
        // connection mutex, one transaction (and WAL commit) per session.
        //
        // This isolates that write path from real file I/O and parsing by
        // driving `HistoryStore` directly from several threads, mirroring
        // `scan_all`'s parallel-workers shape, against a corpus at the scale
        // the issue's acceptance criterion names (~4,000 sessions). Three
        // scenarios:
        //   - "before": today's shape — `observe`, one transaction per
        //     session, immediate per-session rollup maintenance.
        //   - "deferred rollups only": `observe_bulk`, still one transaction
        //     per session, but rollup maintenance deferred to one rebuild at
        //     the end. `diagnostic_probe_commit_count_vs_row_count` (this
        //     module) found this alone barely moves the needle — WAL commit
        //     overhead, not row/statement volume, dominates a
        //     one-transaction-per-session pattern.
        //   - "after": `observe_bulk_batch` in `scanner::SCAN_WRITE_BATCH_SIZE`
        //     chunks (the shape `scanner::scan_all` + `AppState::
        //     reconcile_scanned_batch_if_current` actually run), plus one
        //     rebuild — the real fix, combining both directions the issue
        //     names.
        use crate::model::ToolKind;

        // A uniform light corpus (20 token / 30 tool events per session)
        // measured only a 1.73x speedup — real corpora are not uniform.
        // `performance_v3_to_v6_chained_migration_large_ledger` (this
        // module) models the same shape for a different migration: a
        // minority of "hot" sessions carrying most of a corpus's total
        // event volume, alongside many short "cold" ones. The field
        // recording's arithmetic supports that shape here too: (142.4s -
        // 55.0s) / ~4,094 sessions is ~21ms/session of average growth
        // attributable to rollup maintenance, far more than a uniform
        // 20/30-event session's own measured 0.16ms/session rollup delta —
        // consistent with that growth concentrating in a subset of
        // long-running, high-activity sessions rather than spreading evenly.
        const SESSIONS: usize = 4_000;
        const WORKERS: usize = 8;
        const HOT_SESSIONS: usize = 100;
        const HOT_TOKEN_EVENTS: i64 = 150;
        const HOT_TOOL_EVENTS: i64 = 300;
        const COLD_TOKEN_EVENTS: i64 = 20;
        const COLD_TOOL_EVENTS: i64 = 30;

        fn synthetic_session(id: &str, token_events: i64, tool_events: i64) -> Session {
            let mut fixture = rich_session(id);
            let base = timestamp("2026-01-01T00:00:00Z");
            for n in 0..token_events {
                let input = 10 + n as u64;
                fixture.tokens_history.push(TokenHistoryPoint {
                    timestamp: base + chrono::Duration::minutes(n),
                    model: Some(if n % 2 == 0 { "gpt-a" } else { "gpt-b" }.into()),
                    service_tier: None,
                    request_input_tokens: Some(input),
                    total_tokens: 0,
                    delta: totals(input),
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

        let sessions: Vec<Session> = (0..SESSIONS)
            .map(|index| {
                if index < HOT_SESSIONS {
                    synthetic_session(
                        &format!("probe-hot-{index}"),
                        HOT_TOKEN_EVENTS,
                        HOT_TOOL_EVENTS,
                    )
                } else {
                    synthetic_session(
                        &format!("probe-cold-{index}"),
                        COLD_TOKEN_EVENTS,
                        COLD_TOOL_EVENTS,
                    )
                }
            })
            .collect();

        #[derive(Clone, Copy, PartialEq)]
        enum Mode {
            Before,
            DeferredOnly,
            Batched,
        }

        let run = |label: &str, mode: Mode| -> std::time::Duration {
            let directory = tempdir().unwrap();
            let path = directory.path().join("history.sqlite3");
            let store = std::sync::Arc::new(HistoryStore::open(&path).unwrap());
            let generation = store.begin_scan().unwrap().max(1);

            let started = Instant::now();
            std::thread::scope(|scope| {
                for chunk in sessions.chunks(SESSIONS.div_ceil(WORKERS)) {
                    let store = store.clone();
                    scope.spawn(move || match mode {
                        Mode::Before => {
                            for fixture in chunk {
                                let path = Path::new(&fixture.id).with_extension("jsonl");
                                store.observe(&path, fixture, generation).unwrap();
                            }
                        }
                        Mode::DeferredOnly => {
                            for fixture in chunk {
                                let path = Path::new(&fixture.id).with_extension("jsonl");
                                store.observe_bulk(&path, fixture, generation).unwrap();
                            }
                        }
                        Mode::Batched => {
                            for write_batch in chunk.chunks(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
                                let paths: Vec<PathBuf> = write_batch
                                    .iter()
                                    .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                                    .collect();
                                let items: Vec<(&Path, &Session, i64)> = paths
                                    .iter()
                                    .zip(write_batch)
                                    .map(|(path, fixture)| (path.as_path(), fixture, generation))
                                    .collect();
                                store.observe_bulk_batch(&items).unwrap();
                            }
                        }
                    });
                }
            });
            if mode != Mode::Before {
                store.rebuild_rollups_if_stale().unwrap();
            }
            let elapsed = started.elapsed();
            assert!(!store.rollups_are_stale().unwrap());
            assert_eq!(store.stats().unwrap().sessions, SESSIONS);
            eprintln!("{label}: {SESSIONS} sessions / {WORKERS} workers in {elapsed:?}");
            elapsed
        };

        let before = run(
            "before (observe: one transaction per session, immediate rollups)",
            Mode::Before,
        );
        let deferred_only = run(
            "deferred rollups only (observe_bulk: still one transaction per session)",
            Mode::DeferredOnly,
        );
        let after = run(
            "after (observe_bulk_batch, batches of SCAN_WRITE_BATCH_SIZE, + one rebuild)",
            Mode::Batched,
        );

        eprintln!(
            "probe summary: before={before:?} deferred_only={deferred_only:?} after={after:?} \
             speedup(before/after)={:.2}x",
            before.as_secs_f64() / after.as_secs_f64().max(0.000_001)
        );
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_session_index_overlay_batching_before_and_after() {
        // Issue #141: `commands::spawn_scan`'s session-index thread-name
        // overlay pass used to call `AppState::full_session` (a ledger read,
        // `HistoryStore::load_one` under the hood) and
        // `AppState::persist_session_metadata` (its own durable-write
        // transaction, `HistoryStore::update_snapshot`) once per changed
        // session — the same one-transaction-per-session anti-pattern #132
        // fixed for the scan's own write path, but on a path #132 never
        // touched. Issue #139 then rerouted the persist step through the
        // on-demand full-session loaders, adding a per-session ledger *read*
        // on top of the existing per-session write.
        //
        // This isolates that combined read+write cost from real file I/O by
        // driving `HistoryStore` directly (mirroring
        // `probe_bulk_scan_write_serialization_before_and_after`'s shape),
        // at the scale a real field recording measured: ~4,400 archived
        // sessions, 370 of which the session index changed. "before" is
        // `load_one` + `update_snapshot` per changed session; "after" is one
        // `load_many` plus one `update_snapshot_batch` for the whole pass —
        // exactly what `AppState::full_sessions`/`persist_session_metadata_batch`
        // do over a resident `HistoryStore` with no live-parse fallback
        // (the common post-scan case this pass actually runs in).
        const SESSIONS: usize = 4_400;
        const CHANGED: usize = 370;
        const HOT_SESSIONS: usize = 100;
        const HOT_TOKEN_EVENTS: i64 = 150;
        const HOT_TOOL_EVENTS: i64 = 300;
        const COLD_TOKEN_EVENTS: i64 = 20;
        const COLD_TOOL_EVENTS: i64 = 30;

        fn synthetic_session(id: &str, token_events: i64, tool_events: i64) -> Session {
            use crate::model::ToolKind;
            let mut fixture = rich_session(id);
            let base = timestamp("2026-01-01T00:00:00Z");
            fixture.tokens_history.clear();
            for n in 0..token_events {
                let input = 10 + n as u64;
                fixture.tokens_history.push(TokenHistoryPoint {
                    timestamp: base + chrono::Duration::minutes(n),
                    model: Some(if n % 2 == 0 { "gpt-a" } else { "gpt-b" }.into()),
                    service_tier: None,
                    request_input_tokens: Some(input),
                    total_tokens: 0,
                    delta: totals(input),
                });
            }
            fixture.tool_observations.clear();
            for n in 0..tool_events {
                fixture.tool_observations.push(ToolObservation {
                    call_id: format!("call-overlay-probe-{n}"),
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

        let sessions: Vec<Session> = (0..SESSIONS)
            .map(|index| {
                if index < HOT_SESSIONS {
                    synthetic_session(
                        &format!("overlay-hot-{index}"),
                        HOT_TOKEN_EVENTS,
                        HOT_TOOL_EVENTS,
                    )
                } else {
                    synthetic_session(
                        &format!("overlay-cold-{index}"),
                        COLD_TOKEN_EVENTS,
                        COLD_TOOL_EVENTS,
                    )
                }
            })
            .collect();

        #[derive(Clone, Copy, PartialEq)]
        enum Mode {
            Before,
            Batched,
        }

        let run = |label: &str, mode: Mode| -> std::time::Duration {
            let directory = tempdir().unwrap();
            let path = directory.path().join("history.sqlite3");
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            for chunk in sessions.chunks(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
                let paths: Vec<PathBuf> = chunk
                    .iter()
                    .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                    .collect();
                let items: Vec<(&Path, &Session, i64)> = paths
                    .iter()
                    .zip(chunk)
                    .map(|(path, fixture)| (path.as_path(), fixture, generation))
                    .collect();
                store.observe_bulk_batch(&items).unwrap();
            }
            store.rebuild_rollups_if_stale().unwrap();
            assert_eq!(store.stats().unwrap().sessions, SESSIONS);

            // Stand-in for `session_index::apply`'s output: an arbitrary
            // `CHANGED`-sized subset of the archived sessions.
            let ids: Vec<String> = sessions
                .iter()
                .take(CHANGED)
                .map(|fixture| fixture.effective_storage_id())
                .collect();
            assert_eq!(ids.len(), CHANGED);

            let started = Instant::now();
            match mode {
                Mode::Before => {
                    for id in &ids {
                        let mut loaded = store.load_one(id).unwrap().session;
                        loaded.thread_name = Some("Overlay".into());
                        store.update_snapshot(&loaded).unwrap();
                    }
                }
                Mode::Batched => {
                    let mut loaded = store.load_many(&ids).unwrap();
                    for stored in &mut loaded {
                        stored.session.thread_name = Some("Overlay".into());
                    }
                    let patched: Vec<Session> =
                        loaded.into_iter().map(|stored| stored.session).collect();
                    store.update_snapshot_batch(&patched).unwrap();
                }
            }
            let elapsed = started.elapsed();
            eprintln!("{label}: {CHANGED} changed / {SESSIONS} archived in {elapsed:?}");
            elapsed
        };

        let before = run(
            "before (load_one + update_snapshot, one read+write transaction pair per session)",
            Mode::Before,
        );
        let after = run(
            "after (load_many + update_snapshot_batch, one read + one transaction for the whole pass)",
            Mode::Batched,
        );

        eprintln!(
            "probe summary: before={before:?} after={after:?} speedup(before/after)={:.2}x",
            before.as_secs_f64() / after.as_secs_f64().max(0.000_001)
        );
    }

    fn field_scale_session(index: usize, hot_count: usize) -> Session {
        if index < hot_count {
            crate::model::tests::realistic_session_with_shape(
                &format!("field-hot-{index}"),
                180,
                5,
                6,
            )
        } else {
            crate::model::tests::realistic_session_with_shape(
                &format!("field-cold-{index}"),
                90,
                3,
                3,
            )
        }
    }

    #[test]
    #[ignore = "performance probe; run with `cargo test --release --lib \
                probe_streaming_hydration_peak_allocation_at_realistic_session_size -- \
                --ignored --nocapture` (filtering to this exact test name keeps the \
                process-wide counting allocator from also seeing another concurrently-running \
                test's allocations)"]
    fn probe_streaming_hydration_peak_allocation_at_realistic_session_size() {
        // Streaming-hydration follow-up to #139/#145: reproduces the
        // pre-this-change `load_sessions_inner` shape verbatim (fetch every
        // key, then *every* current snapshot's raw JSON into one
        // process-wide `HashMap` before deserializing any of them, then
        // deserialize while draining that map) as `old_style_load_sessions`
        // below, and compares its peak heap-byte delta against
        // `HistoryStore::stream_sessions`'s — at realistic per-session size,
        // where #139's own ~31 KB-session probe could not have shown the
        // gap this change targets: peak allocation, not steady-state
        // residency.
        const SESSIONS: usize = 300;
        const HOT_SESSIONS: usize = 30;

        // Held for the whole probe so the heap deltas below are its own
        // and not another concurrently-running heap test's (#180).
        let _heap = crate::memory::lock_heap_for_test();
        crate::memory::configure_heap_tracking(true);

        fn old_style_load_sessions(store: &HistoryStore) -> Result<(Vec<StoredSession>, u64)> {
            let connection = store.connection()?;
            let mut key_statement = connection.prepare(
                "SELECT session_key FROM durable_sessions ORDER BY last_seen_at_ms DESC, session_key",
            )?;
            let ordered_keys: Vec<String> = key_statement
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            drop(key_statement);

            let mut snapshot_statement = connection.prepare(
                "SELECT d.session_key, d.identity_key, d.first_event_fingerprint, d.collision, s.session_json
                 FROM durable_sessions d JOIN session_snapshots s
                   ON s.session_key = d.session_key AND s.version = d.current_snapshot_version",
            )?;
            let mut snapshots: HashMap<String, (String, String, bool, Vec<u8>)> = HashMap::new();
            let mut rows = snapshot_statement.query([])?;
            while let Some(row) = rows.next()? {
                snapshots.insert(
                    row.get(0)?,
                    (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?),
                );
            }
            drop(rows);
            drop(snapshot_statement);

            let mut location_statement = connection.prepare(
                "SELECT session_key, path, present, first_seen_at_ms, last_seen_at_ms
                 FROM source_locations ORDER BY session_key, path",
            )?;
            let mut locations_by_key: HashMap<String, Vec<SourceLocation>> = HashMap::new();
            let mut rows = location_statement.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                locations_by_key
                    .entry(key)
                    .or_default()
                    .push(SourceLocation {
                        path: row.get(1)?,
                        present: row.get(2)?,
                        first_seen_at_ms: row.get(3)?,
                        last_seen_at_ms: row.get(4)?,
                    });
            }
            drop(rows);
            drop(location_statement);

            let mut total_bytes: u64 = 0;
            let sessions = ordered_keys
                .into_iter()
                .map(|key| {
                    let (identity_key, first_event_fingerprint, collision, raw) = snapshots
                        .remove(&key)
                        .ok_or_else(|| anyhow!("missing durable session snapshot for {key}"))?;
                    total_bytes += raw.len() as u64;
                    let mut session: Session = serde_json::from_slice(&raw)
                        .with_context(|| format!("corrupt durable session snapshot for {key}"))?;
                    let locations = locations_by_key.remove(&key).unwrap_or_default();
                    let available = locations.iter().any(|location| location.present);
                    session.storage_id = key.clone();
                    session.source_availability = if available {
                        SourceAvailability::Present
                    } else {
                        SourceAvailability::Missing
                    };
                    if let Some(location) = locations
                        .iter()
                        .filter(|location| location.present)
                        .max_by_key(|location| location.last_seen_at_ms)
                        .or_else(|| {
                            locations
                                .iter()
                                .max_by_key(|location| location.last_seen_at_ms)
                        })
                    {
                        session.file_path = location.path.clone();
                    }
                    Ok(StoredSession {
                        key,
                        identity_key,
                        first_event_fingerprint,
                        available,
                        collision,
                        locations,
                        session,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((sessions, total_bytes))
        }

        let sessions: Vec<Session> = (0..SESSIONS)
            .map(|index| field_scale_session(index, HOT_SESSIONS))
            .collect();

        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        let generation = store.begin_scan().unwrap().max(1);
        for chunk in sessions.chunks(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
            let paths: Vec<PathBuf> = chunk
                .iter()
                .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                .collect();
            let items: Vec<(&Path, &Session, i64)> = paths
                .iter()
                .zip(chunk)
                .map(|(path, fixture)| (path.as_path(), fixture, generation))
                .collect();
            store.observe_bulk_batch(&items).unwrap();
        }
        store.rebuild_rollups_if_stale().unwrap();
        assert_eq!(store.stats().unwrap().sessions, SESSIONS);
        drop(sessions);

        let baseline = crate::model::tests::allocated_bytes();
        crate::model::tests::reset_peak_to_current();
        let old_started = Instant::now();
        let (old_sessions, old_bytes) = old_style_load_sessions(&store).unwrap();
        let old_elapsed = old_started.elapsed();
        let old_peak = crate::model::tests::peak_bytes() - baseline;
        let old_net_while_resident = crate::model::tests::allocated_bytes() - baseline;
        assert_eq!(old_sessions.len(), SESSIONS);
        drop(old_sessions);

        // Let the allocator settle back to baseline between the two probes
        // so the "after" peak is not measured against an inflated floor
        // left over from the "before" run's own residual fragmentation.
        let baseline = crate::model::tests::allocated_bytes();
        crate::model::tests::reset_peak_to_current();
        let mut streamed_count = 0usize;
        let new_started = Instant::now();
        let stats = store
            .stream_sessions(|session| {
                streamed_count += 1;
                std::hint::black_box(&session);
                drop(session);
            })
            .unwrap();
        let new_elapsed = new_started.elapsed();
        let new_peak = crate::model::tests::peak_bytes() - baseline;
        let new_net_after = crate::model::tests::allocated_bytes().saturating_sub(baseline);
        assert_eq!(streamed_count, SESSIONS);
        assert_eq!(stats.sessions, SESSIONS);
        assert_eq!(stats.bytes, old_bytes);

        eprintln!(
            "streaming hydration peak allocation at {SESSIONS} sessions \
             ({HOT_SESSIONS} hot / {} cold), {} total corpus bytes:\n\
             \x20 before (Vec<StoredSession>, all raw snapshots in one HashMap first): \
             peak={old_peak} bytes, net-while-resident={old_net_while_resident} bytes, \
             {old_elapsed:?}\n\
             \x20 after  (stream_sessions, one session live at a time):                 \
             peak={new_peak} bytes, net-after={new_net_after} bytes, {new_elapsed:?}\n\
             \x20 peak reduction: {:.1}x, {:.1}% smaller",
            SESSIONS - HOT_SESSIONS,
            old_bytes,
            old_peak as f64 / new_peak.max(1) as f64,
            100.0 * (1.0 - new_peak as f64 / old_peak.max(1) as f64),
        );

        assert!(
            new_peak < old_peak / 4,
            "expected streaming to peak at well under a quarter of the whole-corpus-at-once \
             shape's peak; got {new_peak} vs {old_peak} bytes"
        );
    }

    #[test]
    #[ignore = "performance probe; run with `cargo test --release --lib \
                probe_index_migration_one_time_cost_on_realistic_corpus -- --ignored \
                --nocapture`"]
    fn probe_index_migration_one_time_cost_on_realistic_corpus() {
        // Issue #168's index migration (v8->v9 in `migrate()`) runs `CREATE
        // INDEX IF NOT EXISTS` on `durable_sessions` exactly once, on the
        // startup path, for every existing install. This times that exact
        // statement against a corpus shaped like the real one the issue
        // measured against (4,826 sessions from a 3.5 GB database), reusing
        // `field_scale_session` so the per-session size matches the other
        // realistic-scale probes in this file rather than the ~31 KB
        // synthetic fixtures used elsewhere.
        const SESSIONS: usize = 4_826;
        const HOT_SESSIONS: usize = SESSIONS / 10;

        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            for chunk_start in (0..SESSIONS).step_by(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
                let chunk_end = (chunk_start + crate::scanner::SCAN_WRITE_BATCH_SIZE).min(SESSIONS);
                let sessions: Vec<Session> = (chunk_start..chunk_end)
                    .map(|index| field_scale_session(index, HOT_SESSIONS))
                    .collect();
                let paths: Vec<PathBuf> = sessions
                    .iter()
                    .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                    .collect();
                let items: Vec<(&Path, &Session, i64)> = paths
                    .iter()
                    .zip(&sessions)
                    .map(|(path, fixture)| (path.as_path(), fixture, generation))
                    .collect();
                store.observe_bulk_batch(&items).unwrap();
            }
            store.rebuild_rollups_if_stale().unwrap();
            assert_eq!(store.stats().unwrap().sessions, SESSIONS);
        }

        // Physically remove the v8->v9 index to reproduce exactly what an
        // existing pre-#168 install looks like the moment before its next
        // launch runs this migration — everything else about the schema and
        // every row of data stays untouched.
        rewind_database_to_version(&path, 8);

        let file_bytes = std::fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);

        let connection = Connection::open(&path).unwrap();
        let started = Instant::now();
        connection
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS durable_sessions_last_seen_idx
                   ON durable_sessions(last_seen_at_ms DESC, session_key);",
            )
            .unwrap();
        let elapsed = started.elapsed();

        eprintln!(
            "index migration cost: {SESSIONS} durable_sessions rows, {:.1} MB database file, \
             CREATE INDEX IF NOT EXISTS durable_sessions_last_seen_idx took {elapsed:?}",
            file_bytes as f64 / 1_048_576.0,
        );
    }

    #[test]
    #[ignore = "performance probe; run with `cargo test --release --lib \
                probe_overlay_targeted_update_at_realistic_session_size -- --ignored \
                --nocapture` (filtering to this exact test name keeps the process-wide \
                counting allocator from also seeing another concurrently-running test's \
                allocations)"]
    fn probe_overlay_targeted_update_at_realistic_session_size() {
        // Follow-up to #141's `probe_session_index_overlay_batching_before_and_after`,
        // at realistic per-session size instead of that probe's ~31 KB
        // `synthetic_session`/`rich_session` shape (#141 measured well
        // against that shape and did essentially nothing in the v0.8.10
        // field recording). Compares the shipped #141 shape — one ledger
        // read of the whole changed-session content (`load_many`) plus the
        // general metadata-overlay write, which itself reloads the current
        // snapshot a second time for its divergence check
        // (`update_snapshot_batch`) — against `overlay_thread_names`, which
        // reads the current snapshot exactly once and never accepts (or
        // needs) the full `Session` from the caller at all.
        const SESSIONS: usize = 300;
        const HOT_SESSIONS: usize = 30;
        const CHANGED: usize = 30;

        // Held for the whole probe so the heap deltas below are its own
        // and not another concurrently-running heap test's (#180).
        let _heap = crate::memory::lock_heap_for_test();
        crate::memory::configure_heap_tracking(true);

        let sessions: Vec<Session> = (0..SESSIONS)
            .map(|index| field_scale_session(index, HOT_SESSIONS))
            .collect();

        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        let generation = store.begin_scan().unwrap().max(1);
        for chunk in sessions.chunks(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
            let paths: Vec<PathBuf> = chunk
                .iter()
                .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                .collect();
            let items: Vec<(&Path, &Session, i64)> = paths
                .iter()
                .zip(chunk)
                .map(|(path, fixture)| (path.as_path(), fixture, generation))
                .collect();
            store.observe_bulk_batch(&items).unwrap();
        }
        store.rebuild_rollups_if_stale().unwrap();
        assert_eq!(store.stats().unwrap().sessions, SESSIONS);

        let ids: Vec<String> = sessions
            .iter()
            .take(CHANGED)
            .map(|fixture| fixture.effective_storage_id())
            .collect();
        assert_eq!(ids.len(), CHANGED);
        drop(sessions);

        let baseline = crate::model::tests::allocated_bytes();
        crate::model::tests::reset_peak_to_current();
        let old_started = Instant::now();
        let mut loaded = store.load_many(&ids).unwrap();
        for stored in &mut loaded {
            stored.session.thread_name = Some("Overlay".into());
        }
        let patched: Vec<Session> = loaded.into_iter().map(|stored| stored.session).collect();
        store.update_snapshot_batch(&patched).unwrap();
        let old_elapsed = old_started.elapsed();
        let old_peak = crate::model::tests::peak_bytes() - baseline;

        let baseline = crate::model::tests::allocated_bytes();
        crate::model::tests::reset_peak_to_current();
        let updates: Vec<(String, Option<String>)> = ids
            .iter()
            .map(|id| (id.clone(), Some("Overlay (targeted)".into())))
            .collect();
        let new_started = Instant::now();
        store.overlay_thread_names(&updates).unwrap();
        let new_elapsed = new_started.elapsed();
        let new_peak = crate::model::tests::peak_bytes() - baseline;

        for id in &ids {
            assert_eq!(
                store.load_one(id).unwrap().session.thread_name.as_deref(),
                Some("Overlay (targeted)")
            );
        }

        eprintln!(
            "overlay targeted update at {SESSIONS} archived / {CHANGED} changed \
             ({HOT_SESSIONS} hot / {} cold):\n\
             \x20 before (full_sessions-equivalent load_many + update_snapshot_batch): \
             peak={old_peak} bytes, {old_elapsed:?}\n\
             \x20 after  (overlay_thread_names, targeted two-column UPDATE):  \
             peak={new_peak} bytes, {new_elapsed:?}\n\
             \x20 speedup(before/after)={:.2}x, peak reduction={:.1}x",
            SESSIONS - HOT_SESSIONS,
            old_elapsed.as_secs_f64() / new_elapsed.as_secs_f64().max(0.000_001),
            old_peak as f64 / new_peak.max(1) as f64,
        );

        assert!(
            new_peak < old_peak / 2,
            "expected the targeted overlay update to peak at well under half of the \
             full-session-load shape's peak; got {new_peak} vs {old_peak} bytes"
        );
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_hydration_and_post_scan_rehydrate_at_field_recording_scale() {
        // Issues #140/#132/#139, Phase 1: a v0.8.8 field recording (~4,300
        // files / 4,379 sessions) measured `startup.history_hydrate` at
        // 33,191ms and a ~40-45s residual in `startup.bulk_scan` that no
        // metric named. This probe reproduces both at the same scale against
        // a real SQLite-backed `HistoryStore`, on a synthetic corpus (this
        // machine has no real corpus that size) shaped like
        // `probe_bulk_scan_write_serialization_before_and_after`: a minority
        // of "hot" sessions carrying most of the event volume alongside many
        // "cold" ones, with every field #41/#42/#44 added populated on every
        // session so the serialized shape matches what a current release
        // actually archives (see `EXPECTED_SESSION_WIRE_SHAPE` in
        // `scan_cache.rs` for that shape's inventory).
        use crate::model::ToolKind;

        const SESSIONS: usize = 4_300;
        const HOT_SESSIONS: usize = 100;
        const HOT_TOKEN_EVENTS: i64 = 150;
        const HOT_TOOL_EVENTS: i64 = 300;
        const COLD_TOKEN_EVENTS: i64 = 20;
        const COLD_TOOL_EVENTS: i64 = 30;
        // A scan that finds ~1% of sources gone (moved/deleted since the
        // last scan) is a realistic upper bound for an ordinary warm start;
        // it is what `finish_history_scan` actually has to react to.
        const MISSING_FRACTION: usize = 100;

        fn synthetic_session(id: &str, token_events: i64, tool_events: i64) -> Session {
            let mut fixture = rich_session(id);
            let base = timestamp("2026-01-01T00:00:00Z");
            for n in 0..token_events {
                let input = 10 + n as u64;
                fixture.tokens_history.push(TokenHistoryPoint {
                    timestamp: base + chrono::Duration::minutes(n),
                    model: Some(if n % 2 == 0 { "gpt-a" } else { "gpt-b" }.into()),
                    service_tier: None,
                    request_input_tokens: Some(input),
                    total_tokens: 0,
                    delta: totals(input),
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

        let sessions: Vec<Session> = (0..SESSIONS)
            .map(|index| {
                if index < HOT_SESSIONS {
                    synthetic_session(
                        &format!("probe-hot-{index}"),
                        HOT_TOKEN_EVENTS,
                        HOT_TOOL_EVENTS,
                    )
                } else {
                    synthetic_session(
                        &format!("probe-cold-{index}"),
                        COLD_TOKEN_EVENTS,
                        COLD_TOOL_EVENTS,
                    )
                }
            })
            .collect();

        let directory = tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        let generation = store.begin_scan().unwrap().max(1);
        for chunk in sessions.chunks(crate::scanner::SCAN_WRITE_BATCH_SIZE) {
            let paths: Vec<PathBuf> = chunk
                .iter()
                .map(|fixture| Path::new(&fixture.id).with_extension("jsonl"))
                .collect();
            let items: Vec<(&Path, &Session, i64)> = paths
                .iter()
                .zip(chunk)
                .map(|(path, fixture)| (path.as_path(), fixture, generation))
                .collect();
            store.observe_bulk_batch(&items).unwrap();
        }
        store.rebuild_rollups_if_stale().unwrap();
        assert_eq!(store.stats().unwrap().sessions, SESSIONS);

        // Phase 1a: startup hydration shape and cost — mirrors
        // `AppState::hydrate_history`'s call to `load_sessions_with_stats`.
        let started = Instant::now();
        let (loaded, stats) = store.load_sessions_with_stats().unwrap();
        let hydrate_elapsed = started.elapsed();
        assert_eq!(loaded.len(), SESSIONS);
        eprintln!(
            "startup hydration: {SESSIONS} sessions / {} bytes in {hydrate_elapsed:?} \
             ({:.1} bytes/session)",
            stats.bytes,
            stats.bytes as f64 / SESSIONS as f64
        );

        // Phase 1b: a second scan where the first `MISSING_FRACTION` cold
        // sessions' sources are not re-observed (simulating moved/deleted
        // transcripts), then finished. Compares the old "full rehydrate"
        // shape (issue #140's discovery: `finish_history_scan` used to call
        // the same wholesale `hydrate_history` startup uses) against the
        // fix's surgical reload of only the sessions `finish_scan` reports
        // as changed.
        let second_generation = store.begin_scan().unwrap();
        let missing_range = HOT_SESSIONS..HOT_SESSIONS + MISSING_FRACTION;
        for (index, fixture) in sessions.iter().enumerate() {
            if missing_range.contains(&index) {
                continue;
            }
            let path = Path::new(&fixture.id).with_extension("jsonl");
            store
                .observe_bulk(&path, fixture, second_generation)
                .unwrap();
        }
        store.rebuild_rollups_if_stale().unwrap();

        let started = Instant::now();
        let affected_keys = store.finish_scan(second_generation).unwrap();
        let finish_scan_elapsed = started.elapsed();
        assert_eq!(
            affected_keys.len(),
            MISSING_FRACTION,
            "the sessions not re-observed in the second generation must be exactly the ones \
             finish_scan reports as changed"
        );

        let started = Instant::now();
        for key in &affected_keys {
            store.load_one(key).unwrap();
        }
        let surgical_reload_elapsed = started.elapsed();

        let started = Instant::now();
        let (_, full_rehydrate_stats) = store.load_sessions_with_stats().unwrap();
        let full_rehydrate_elapsed = started.elapsed();
        assert_eq!(full_rehydrate_stats.sessions, SESSIONS);

        eprintln!(
            "post-scan missing-path pass at {SESSIONS} sessions, {MISSING_FRACTION} newly \
             missing: finish_scan={finish_scan_elapsed:?} \
             surgical_reload({}session)={surgical_reload_elapsed:?} \
             full_rehydrate(what finish_history_scan used to do)={full_rehydrate_elapsed:?} \
             speedup={:.1}x",
            affected_keys.len(),
            full_rehydrate_elapsed.as_secs_f64()
                / (finish_scan_elapsed + surgical_reload_elapsed)
                    .as_secs_f64()
                    .max(0.000_001)
        );
    }

    #[test]
    #[ignore = "diagnostic probe; run with --release --ignored --nocapture"]
    fn diagnostic_probe_commit_count_vs_row_count() {
        // Not a golden test — a throwaway diagnostic to isolate whether the
        // #132 write cost is dominated by per-COMMIT overhead (WAL fsync) or
        // by row/statement volume. Compares N single-row transactions
        // against 1 transaction holding all N rows, on the same connection
        // settings this store actually uses.
        const N: usize = 4000;
        let directory = tempdir().unwrap();
        let path = directory.path().join("probe.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        connection.busy_timeout(Duration::from_secs(5)).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE probe(id INTEGER PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();

        let started = Instant::now();
        for n in 0..N {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            transaction
                .execute(
                    "INSERT INTO probe(id, value) VALUES (?1, ?2)",
                    params![n as i64, format!("value-{n}")],
                )
                .unwrap();
            transaction.commit().unwrap();
        }
        let many_commits = started.elapsed();
        eprintln!("{N} single-row transactions (N commits): {many_commits:?}");

        connection.execute("DELETE FROM probe", []).unwrap();
        let started = Instant::now();
        {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            for n in 0..N {
                transaction
                    .execute(
                        "INSERT INTO probe(id, value) VALUES (?1, ?2)",
                        params![n as i64, format!("value-{n}")],
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();
        }
        let one_commit = started.elapsed();
        eprintln!("{N} rows in 1 transaction (1 commit): {one_commit:?}");
        eprintln!(
            "ratio: {:.1}x",
            many_commits.as_secs_f64() / one_commit.as_secs_f64().max(0.000_001)
        );
    }

    /// Builds a `Session` whose every `TokenTotals` field and every
    /// `ToolMetrics` counter — including the issue #44 origin-dimension
    /// counters — is non-zero and pairwise distinct within its struct,
    /// spread across three consecutive hour buckets on 2026-01-01 (00:xx,
    /// 01:xx, 02:xx).
    fn every_dimension_session(id: &str) -> Session {
        use crate::model::ToolKind;
        let mut fixture = session(id, 1);

        // Token dimension: one event per bucket. Field values (grouped by
        // dimension across all three events) are pairwise distinct: input=93,
        // cached=103, cache_creation=115, output=127, reasoning=137,
        // total=221.
        let token_event = |at: &str,
                           input: u64,
                           cached: u64,
                           cache_creation: u64,
                           output: u64,
                           reasoning: u64,
                           total: u64| TokenHistoryPoint {
            timestamp: timestamp(at),
            model: Some("gpt-dimension".into()),
            service_tier: None,
            request_input_tokens: Some(input),
            total_tokens: total,
            delta: TokenTotals {
                input_tokens: input,
                cached_input_tokens: cached,
                cache_creation_input_tokens: cache_creation,
                output_tokens: output,
                reasoning_output_tokens: reasoning,
                total_tokens: total,
                ..Default::default()
            },
        };
        fixture.tokens_history = vec![
            token_event("2026-01-01T00:30:00Z", 11, 13, 17, 19, 23, 101),
            token_event("2026-01-01T01:15:00Z", 29, 31, 37, 41, 43, 47),
            token_event("2026-01-01T02:45:00Z", 53, 59, 61, 67, 71, 73),
        ];
        let mut total = TokenTotals::default();
        for point in &fixture.tokens_history {
            total += &point.delta;
        }
        fixture.tokens_total = total;

        // Tool dimension: 100 observations across the same three buckets.
        // Kind counts: reads=12, searches=14, mutations=20, commands=25,
        // other=29 (calls=100). The 20 mutations form 7 distinct
        // (turn, target) chains: 4 one-shot chains plus 3 repeat chains of
        // length 8, 5, and 3 — giving mutation_targets=7,
        // one_shot_mutations=4, retry_count=20-7=13. Outcome counts:
        // successes=31, failures=33, unknown=36. Origin counts (issue #44):
        // core=15, mcp=17, provider=23, unknown_origin=45 — `unknown` models
        // ledger facts recorded before the origin dimension existed, mixed
        // in alongside fresh core/mcp/provider calls. duration_ms and
        // output_bytes are concentrated on one call so their totals (555,
        // 9999) stay distinct from every other counter. Every one of these
        // 18 values — 100, 12, 14, 20, 25, 29, 31, 33, 36, 7, 4, 13, 15, 17,
        // 23, 45, 555, 9999 — is pairwise distinct, matching ToolMetrics's
        // 18 fields. Both mutation chains and plain calls are round-robined
        // across all three hour buckets (with minutes kept inside the
        // window used below) so bucket 1's rollup-served path and buckets
        // 0/2's edge path both carry every dimension's data.
        struct Call {
            at: String,
            kind: ToolKind,
            turn: Option<&'static str>,
            target: Option<&'static str>,
        }
        let hours = ["00", "01", "02"];
        // Bucket-safe minute for a running sequence number: bucket 0 (hour
        // 00) must stay >= :15 and bucket 2 (hour 02) must stay <= :50 to
        // remain inside the [00:15, 02:50] window exercised below; bucket 1
        // (hour 01) is fully inside the window regardless of minute.
        let safe_minute = |bucket: usize, seq: usize| -> usize {
            match bucket {
                0 => 15 + seq % 45,
                2 => seq % 51,
                _ => seq % 60,
            }
        };
        let mut calls: Vec<Call> = Vec::new();
        let mutation_chains: &[(&str, &str, usize)] = &[
            ("turn-b", "target-b", 8),
            ("turn-c", "target-c", 5),
            ("turn-d", "target-d", 3),
            ("turn-e", "target-e", 1),
            ("turn-f", "target-f", 1),
            ("turn-g", "target-g", 1),
            ("turn-h", "target-h", 1),
        ];
        for (turn, target, count) in mutation_chains {
            for _ in 0..*count {
                let index = calls.len();
                let bucket = index % 3;
                let minute = safe_minute(bucket, index);
                let at = format!("2026-01-01T{}:{minute:02}:00Z", hours[bucket]);
                calls.push(Call {
                    at,
                    kind: ToolKind::Mutation,
                    turn: Some(turn),
                    target: Some(target),
                });
            }
        }
        assert_eq!(
            calls.len(),
            20,
            "fixture sanity check: mutation chain calls"
        );

        let plain_kinds = [
            (ToolKind::Read, 12usize),
            (ToolKind::Search, 14),
            (ToolKind::Command, 25),
            (ToolKind::Other, 29),
        ];
        for (kind, count) in plain_kinds {
            for _ in 0..count {
                let index = calls.len();
                let bucket = index % 3;
                let minute = safe_minute(bucket, index);
                let at = format!("2026-01-01T{}:{minute:02}:00Z", hours[bucket]);
                calls.push(Call {
                    at,
                    kind,
                    turn: None,
                    target: None,
                });
            }
        }
        assert_eq!(
            calls.len(),
            100,
            "fixture sanity check: reads+searches+mutations+commands+other"
        );

        let outcomes: Vec<ToolOutcome> = std::iter::repeat_n(ToolOutcome::Success, 31)
            .chain(std::iter::repeat_n(ToolOutcome::Failure, 33))
            .chain(std::iter::repeat_n(ToolOutcome::Unknown, 36))
            .collect();
        assert_eq!(outcomes.len(), 100);

        let origins: Vec<ToolOrigin> = std::iter::repeat_n(ToolOrigin::Core, 15)
            .chain(std::iter::repeat_n(ToolOrigin::Mcp, 17))
            .chain(std::iter::repeat_n(ToolOrigin::Provider, 23))
            .chain(std::iter::repeat_n(ToolOrigin::Unknown, 45))
            .collect();
        assert_eq!(origins.len(), 100);

        fixture.tool_observations = calls
            .into_iter()
            .zip(outcomes)
            .zip(origins)
            .enumerate()
            .map(|(index, ((call, outcome), origin))| ToolObservation {
                call_id: format!("dimension-call-{index}"),
                turn_id: call.turn.map(Into::into),
                harness: codex_provider_id(),
                model: Some("gpt-dimension".into()),
                timestamp: timestamp(&call.at),
                kind: call.kind,
                name: "tool".into(),
                namespace: None,
                providers: Vec::new(),
                effective_tools: Vec::new(),
                target: call.target.map(Into::into),
                resource_id: None,
                origin,
                shell_family: None,
                language: None,
                outcome,
                duration_ms: Some(if index == 0 { 555 } else { 0 }),
                output_bytes: if index == 0 { 9999 } else { 0 },
            })
            .collect();

        fixture.last_event_at = timestamp("2026-01-01T02:45:00Z");
        fixture
    }

    /// Every field of the serialized value must be a non-negative integer
    /// that is both non-zero and pairwise distinct from every other field —
    /// reflection-based (`serde_json`), not a hand-maintained field list, so
    /// a newly added dimension is included automatically without anyone
    /// remembering to update this test.
    fn assert_all_fields_nonzero_and_distinct(value: &serde_json::Value, label: &str) {
        let object = value
            .as_object()
            .unwrap_or_else(|| panic!("{label} did not serialize to a JSON object"));
        let mut seen = HashSet::new();
        for (field, field_value) in object {
            let n = field_value
                .as_u64()
                .unwrap_or_else(|| panic!("{label}.{field} is not a plain non-negative integer"));
            assert_ne!(
                n, 0,
                "{label}.{field} is zero in the golden fixture; a field that silently defaults \
                 to zero must fail this guard rather than pass vacuously"
            );
            assert!(
                seen.insert(n),
                "{label}.{field} = {n} collides with another field's value in this fixture; \
                 dimensions must be pairwise distinct or a field swap would go undetected"
            );
        }
    }

    #[test]
    fn ledger_range_totals_match_oracle_for_every_nonzero_distinct_dimension() {
        // Invariant 3: strengthens the golden ledger-vs-oracle comparison so
        // a newly added dimension is exercised without anyone extending a
        // fixture by hand. `every_dimension_session` populates every
        // TokenTotals field and every ToolMetrics counter with a distinct,
        // non-zero value, and the window below straddles buckets so the
        // rollup-served path and the sub-hour edge path are both exercised
        // in the same call.
        let (_directory, store) = store();
        let fixture = every_dimension_session("every-dimension");
        let generation = store.begin_scan().unwrap().max(1);
        let key = store
            .observe(Path::new("every-dimension.jsonl"), &fixture, generation)
            .unwrap()
            .key;

        let windows: Vec<RangeWindow> = vec![(
            Some(timestamp("2026-01-01T00:15:00Z")),
            Some(timestamp("2026-01-01T02:50:00Z")),
        )];
        let expected = &fixture.range_totals_multi(&windows)[0];

        assert_all_fields_nonzero_and_distinct(
            &serde_json::to_value(&expected.tokens).unwrap(),
            "tokens",
        );
        assert_all_fields_nonzero_and_distinct(
            &serde_json::to_value(&expected.tool_metrics).unwrap(),
            "tool_metrics",
        );

        let from_ledger = store
            .range_totals_multi(std::slice::from_ref(&key), &windows)
            .unwrap();
        let actual = from_ledger[0]
            .get(&key)
            .expect("window has data for this session");
        assert_eq!(&actual.tokens, &expected.tokens, "tokens");
        assert_eq!(&actual.tool_metrics, &expected.tool_metrics, "tool_metrics");
    }

    #[test]
    fn backfill_project_identity_selects_keys_before_any_snapshot_blob() {
        // Invariant 4: structural proxy for the migration backfill's memory
        // shape. A true peak-RSS measurement is impractical in a unit test,
        // so this instead asserts the query shape `backfill_project_identities`
        // actually issues: its first pass (`BACKFILL_PROJECT_IDENTITY_KEYS_SQL`)
        // selects only session keys, never a snapshot blob, and its
        // per-session fetch (`BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL`) is
        // scoped to exactly one session at a time. A ledger can hold
        // thousands of sessions with multi-megabyte snapshots each
        // (AGENTS.md); a query that returned every `session_json` at once
        // would exhaust memory well before that, the same class of defect
        // the v1->v2 fact backfill earlier in this file was already written
        // to avoid.
        assert!(
            !BACKFILL_PROJECT_IDENTITY_KEYS_SQL
                .to_lowercase()
                .contains("session_json"),
            "the first-pass query must select only session keys, not snapshot blobs: {}",
            BACKFILL_PROJECT_IDENTITY_KEYS_SQL
        );
        assert!(
            BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL.contains("WHERE d.session_key = ?1"),
            "the snapshot fetch must be scoped to exactly one session per query: {}",
            BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL
        );
        assert!(
            !BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL
                .to_lowercase()
                .contains(" in ("),
            "the snapshot fetch must not batch multiple sessions' blobs into one query: {}",
            BACKFILL_PROJECT_IDENTITY_SNAPSHOT_SQL
        );
    }

    // -- Issue #162: rebuild_from_transcripts ---------------------------------

    /// A `session_meta`, one `token_count` event carrying real usage (so
    /// `tokens_history` is non-empty and this session is never treated as
    /// "provisional" by `observe_one_in_transaction`'s fingerprint logic),
    /// then `duplicate_count` more `token_count` events in the same turn
    /// reporting byte-identical `rate_limits` — issue #153's collapse
    /// target. A fresh parse of this file collapses the whole run (the
    /// initial event plus every duplicate) into exactly one
    /// `RateLimitSnapshotPoint` with `observation_count == duplicate_count + 1`.
    fn write_duplicate_heavy_codex_transcript(
        path: &Path,
        session_id: &str,
        duplicate_count: usize,
    ) {
        assert!(duplicate_count < 55, "keeps every event inside one minute");
        let mut contents = String::new();
        contents.push_str(&format!(
            r#"{{"timestamp":"2026-08-01T00:00:00Z","type":"session_meta","payload":{{"id":"{session_id}","timestamp":"2026-08-01T00:00:00Z"}}}}"#
        ));
        contents.push('\n');
        contents.push_str(
            r#"{"timestamp":"2026-08-01T00:00:01Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.5"}}"#,
        );
        contents.push('\n');
        contents.push_str(
            r#"{"timestamp":"2026-08-01T00:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":0,"total_tokens":150},"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":0,"total_tokens":150},"model_context_window":128000},"rate_limits":{"limit_id":"codex","primary":{"used_percent":10.0,"window_minutes":300,"resets_at":1784998800},"secondary":{"used_percent":5.0,"window_minutes":10080,"resets_at":1785603600}}}}"#,
        );
        contents.push('\n');
        for i in 0..duplicate_count {
            let second = 3 + i;
            contents.push_str(&format!(
                r#"{{"timestamp":"2026-08-01T00:00:{second:02}Z","type":"event_msg","payload":{{"type":"token_count","info":null,"rate_limits":{{"limit_id":"codex","primary":{{"used_percent":10.0,"window_minutes":300,"resets_at":1784998800}},"secondary":{{"used_percent":5.0,"window_minutes":10080,"resets_at":1785603600}}}}}}}}"#
            ));
            contents.push('\n');
        }
        std::fs::write(path, contents).unwrap();
    }

    /// The inverse of collapsing: expands one (possibly-collapsed) point back
    /// into `observation_count` individual, uncollapsed points — simulating
    /// what a session's stored `rate_limits_history` looked like before
    /// #153 shipped (every point a run of exactly one). Timestamps are not
    /// reconstructed faithfully; only the point *count* matters to these
    /// tests.
    fn expand_uncollapsed(point: &RateLimitSnapshotPoint) -> Vec<RateLimitSnapshotPoint> {
        (0..point.observation_count.max(1))
            .map(|_| RateLimitSnapshotPoint {
                timestamp: point.timestamp,
                turn_id: point.turn_id.clone(),
                limit_id: point.limit_id.clone(),
                primary: point.primary.clone(),
                secondary: point.secondary.clone(),
                run_started_at: None,
                observation_count: 1,
            })
            .collect()
    }

    #[test]
    fn rebuild_reduces_stored_rate_limit_points_on_a_duplicate_heavy_fixture() {
        // End-to-end evidence test (issue #162's own deliverable): seeds the
        // ledger with a pre-#153-shaped (uncollapsed) snapshot, then asks
        // rebuild_from_transcripts to re-parse the real transcript through
        // the real (post-#153) parser and durably rewrite it. This is the
        // "did it actually work" check the field recording exists for —
        // asserting on the parser's own collapsing logic elsewhere is not
        // enough; this proves the rebuild path reaches it.
        let (_directory, store) = store();
        let transcripts = tempdir().unwrap();
        let path = transcripts.path().join("duplicate-heavy.jsonl");
        write_duplicate_heavy_codex_transcript(&path, "dup-session", 40);

        let parsed_fresh = crate::parser::parse_file(&path, false).unwrap().unwrap();
        assert_eq!(
            parsed_fresh.rate_limits_history.len(),
            1,
            "the whole duplicate run collapses into one point through the real parser"
        );
        assert_eq!(parsed_fresh.rate_limits_history[0].observation_count, 41);

        let mut pre_rebuild = parsed_fresh.clone();
        pre_rebuild.rate_limits_history = parsed_fresh
            .rate_limits_history
            .iter()
            .flat_map(expand_uncollapsed)
            .collect();
        assert_eq!(pre_rebuild.rate_limits_history.len(), 41);

        let generation = store.begin_scan().unwrap();
        let seeded = store.observe(&path, &pre_rebuild, generation).unwrap();
        assert_eq!(
            store
                .load_one(&seeded.key)
                .unwrap()
                .session
                .rate_limits_history
                .len(),
            41,
            "the seeded ledger row must start out uncollapsed"
        );

        let mut rewritten_keys = Vec::new();
        let outcome = store
            .rebuild_from_transcripts(
                |_done, _total| {},
                |outcome| rewritten_keys.push(outcome.stored.key.clone()),
                || false,
                None,
            )
            .unwrap();

        assert_eq!(outcome.sessions_considered, 1);
        assert_eq!(outcome.sessions_reparsed, 1);
        assert_eq!(outcome.sessions_missing_transcript, 0);
        assert_eq!(outcome.sessions_failed, 0);
        assert!(!outcome.cancelled);
        assert_eq!(rewritten_keys, vec![seeded.key.clone()]);

        assert_eq!(outcome.before.rate_limit_points, 41);
        assert_eq!(outcome.after.rate_limit_points, 1);
        assert!(
            outcome.after.rate_limit_points < outcome.before.rate_limit_points,
            "rebuild must reduce the stored point count on this duplicate-heavy fixture"
        );
        assert!(
            outcome.after.session_json_bytes < outcome.before.session_json_bytes,
            "collapsing fewer, richer points must also shrink session_json bytes"
        );

        let reloaded = store.load_one(&seeded.key).unwrap();
        assert_eq!(reloaded.session.rate_limits_history.len(), 1);
        assert_eq!(
            reloaded.session.rate_limits_history[0].observation_count,
            41
        );
    }

    #[test]
    fn rebuild_keeps_the_stored_snapshot_when_the_source_transcript_is_gone() {
        // Requirement: "sessions whose source transcript no longer exists
        // must keep their current stored snapshot, not be dropped." The
        // ledger is the only remaining record for such a session, so a
        // maintenance rebuild must never be able to erase it.
        let (_directory, store) = store();
        let transcripts = tempdir().unwrap();
        // Never written to disk: `rebuild_from_transcripts` must see this
        // path does not exist and leave the session alone.
        let path = transcripts.path().join("gone.jsonl");

        let original = rich_session("still-here");
        let generation = store.begin_scan().unwrap();
        let seeded = store.observe(&path, &original, generation).unwrap();

        let mut rewritten_keys = Vec::new();
        let outcome = store
            .rebuild_from_transcripts(
                |_done, _total| {},
                |outcome| rewritten_keys.push(outcome.stored.key.clone()),
                || false,
                None,
            )
            .unwrap();

        assert_eq!(outcome.sessions_considered, 1);
        assert_eq!(outcome.sessions_reparsed, 0);
        assert_eq!(outcome.sessions_missing_transcript, 1);
        assert_eq!(outcome.sessions_failed, 0);
        assert!(
            rewritten_keys.is_empty(),
            "a missing transcript must never be rewritten"
        );
        // Evidence is unchanged too: nothing about this session's stored
        // content moved.
        assert_eq!(
            outcome.before.rate_limit_points,
            outcome.after.rate_limit_points
        );
        assert_eq!(
            outcome.before.session_json_bytes,
            outcome.after.session_json_bytes
        );

        let reloaded = store.load_one(&seeded.key).unwrap();
        assert_eq!(reloaded.session.tokens_history, original.tokens_history);
        assert_eq!(
            reloaded.session.tool_observations,
            original.tool_observations
        );
        assert_eq!(
            reloaded.session.optimization_findings,
            original.optimization_findings
        );
    }

    #[test]
    fn rebuild_cancellation_leaves_already_written_sessions_intact_and_unprocessed_ones_unchanged()
    {
        // Requirement: cancelling mid-rebuild must not lose or corrupt
        // anything — everything already durably rewritten stays rewritten,
        // and everything not yet reached is untouched.
        let (_directory, store) = store();
        let transcripts = tempdir().unwrap();

        let first_path = transcripts.path().join("first.jsonl");
        write_duplicate_heavy_codex_transcript(&first_path, "first-session", 20);
        let first_parsed = crate::parser::parse_file(&first_path, false)
            .unwrap()
            .unwrap();
        let mut first_uncollapsed = first_parsed.clone();
        first_uncollapsed.rate_limits_history = first_parsed
            .rate_limits_history
            .iter()
            .flat_map(expand_uncollapsed)
            .collect();

        let second_path = transcripts.path().join("second.jsonl");
        write_duplicate_heavy_codex_transcript(&second_path, "second-session", 20);
        let second_parsed = crate::parser::parse_file(&second_path, false)
            .unwrap()
            .unwrap();
        let mut second_uncollapsed = second_parsed.clone();
        second_uncollapsed.rate_limits_history = second_parsed
            .rate_limits_history
            .iter()
            .flat_map(expand_uncollapsed)
            .collect();

        let generation = store.begin_scan().unwrap();
        let first_seeded = store
            .observe(&first_path, &first_uncollapsed, generation)
            .unwrap();
        let second_seeded = store
            .observe(&second_path, &second_uncollapsed, generation)
            .unwrap();

        // Cancel after exactly one session is durably rewritten. Which of
        // the two `stream_sessions` reaches first is not asserted on (it
        // depends on wall-clock `last_seen_at_ms`, not test-controlled) —
        // only that cancellation stops *after* one and *before* the other,
        // regardless of which is which.
        let cancel_after = std::sync::atomic::AtomicUsize::new(0);
        let mut rewritten_keys = Vec::new();
        let outcome = store
            .rebuild_from_transcripts(
                |_done, _total| {},
                |outcome| rewritten_keys.push(outcome.stored.key.clone()),
                || cancel_after.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 1,
                None,
            )
            .unwrap();

        assert!(outcome.cancelled);
        assert_eq!(outcome.sessions_considered, 2);
        assert_eq!(
            outcome.sessions_reparsed
                + outcome.sessions_missing_transcript
                + outcome.sessions_failed,
            1,
            "cancellation must stop before the second session is touched at all"
        );
        assert_eq!(
            rewritten_keys.len(),
            1,
            "cancellation must durably rewrite exactly one session before stopping"
        );
        let rewritten_key = rewritten_keys[0].clone();
        assert!(rewritten_key == first_seeded.key || rewritten_key == second_seeded.key);

        // The rewritten session picked up the real parser's collapse...
        let rewritten_parsed = if rewritten_key == first_seeded.key {
            &first_parsed
        } else {
            &second_parsed
        };
        let reloaded_rewritten = store.load_one(&rewritten_key).unwrap();
        assert_eq!(
            reloaded_rewritten.session.rate_limits_history.len(),
            rewritten_parsed.rate_limits_history.len()
        );

        // ...while the session cancellation stopped before is byte-for-byte
        // its pre-rebuild (uncollapsed) self.
        let untouched_key = if rewritten_key == first_seeded.key {
            second_seeded.key.clone()
        } else {
            first_seeded.key.clone()
        };
        let untouched_original = if untouched_key == first_seeded.key {
            &first_uncollapsed
        } else {
            &second_uncollapsed
        };
        let reloaded_untouched = store.load_one(&untouched_key).unwrap();
        assert_eq!(
            reloaded_untouched.session.rate_limits_history,
            untouched_original.rate_limits_history
        );

        // A cancelled rebuild must still leave *this* process's ledger
        // reads consistent immediately — it does not defer that to the next
        // restart's crash-safety check.
        assert!(!store.rollups_are_stale().unwrap());
    }

    #[test]
    fn rebuild_survives_a_hard_kill_before_any_cleanup_runs() {
        // The crash-safety precedent this issue was told to follow (#132's
        // `rollups_stale` marker) protects any caller of `observe_bulk`/
        // `observe_bulk_batch`, not just a normal bulk scan. This test
        // bypasses `rebuild_from_transcripts` entirely and calls
        // `observe_bulk` directly — simulating a rebuild killed so abruptly
        // (process kill, power loss) that not even its own graceful
        // cancellation cleanup (which `rebuild_from_transcripts` always runs,
        // see the cancellation test above) ever executes — to prove the
        // store's own reopen-time check is what actually saves it, not
        // anything rebuild-specific.
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let untouched_fixture = rich_session("untouched");
        let rewritten_fixture = rich_session("rewritten");
        let untouched_key;
        let rewritten_key;
        {
            let store = HistoryStore::open(&path).unwrap();
            let generation = store.begin_scan().unwrap().max(1);
            untouched_key = store
                .observe(Path::new("untouched.jsonl"), &untouched_fixture, generation)
                .unwrap()
                .key;
            // Only this one goes through the deferred-rollup bulk path, the
            // same one `flush_rebuild_batch` uses, and only this one gets
            // "rewritten" — mirroring a rebuild interrupted partway through
            // its worklist.
            let outcome = store
                .observe_bulk(Path::new("rewritten.jsonl"), &rewritten_fixture, generation)
                .unwrap();
            rewritten_key = outcome.stored.key;
            assert!(outcome.rollups_deferred);
            assert!(store.rollups_are_stale().unwrap());
            // Dropped here without ever calling rebuild_rollups_if_stale —
            // the simulated hard kill. Nothing further is written to this
            // database file.
        }

        let reopened = HistoryStore::open(&path).unwrap();
        assert!(
            !reopened.rollups_are_stale().unwrap(),
            "reopening after a hard kill must rebuild stale rollups before returning"
        );

        // Nothing was lost: both sessions are still fully readable, one
        // still its pre-rebuild self, the other holding what the
        // interrupted rebuild managed to write.
        let windows: Vec<RangeWindow> = vec![(None, None)];
        for (label, key, fixture) in [
            ("untouched fixture", &untouched_key, &untouched_fixture),
            ("rewritten fixture", &rewritten_key, &rewritten_fixture),
        ] {
            let from_ledger = reopened
                .range_totals_multi(std::slice::from_ref(key), &windows)
                .unwrap();
            let expected = fixture.range_totals_multi(&windows);
            let expected = &expected[0];
            let actual = from_ledger[0].get(key).expect(label);
            assert_eq!(&actual.tokens, &expected.tokens, "{label}");
            assert_eq!(&actual.tool_metrics, &expected.tool_metrics, "{label}");
        }
    }

    #[test]
    fn vacuum_shrinks_the_file_after_a_rebuild_removes_content() {
        // Requirement: "SQLite reuses freed pages rather than shrinking, so
        // without [VACUUM] the file stays [large] even once its contents
        // shrink." This is the file-size half of that claim, exercised
        // end-to-end: write enough duplicate-heavy content that collapsing
        // it materially shrinks `session_json`, rebuild, VACUUM, and assert
        // the on-disk file actually got smaller — not just its logical
        // content.
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let store = HistoryStore::open(&path).unwrap();
        let transcripts = tempdir().unwrap();

        let generation = store.begin_scan().unwrap();
        const SESSION_COUNT: usize = 60;
        for i in 0..SESSION_COUNT {
            let session_id = format!("vacuum-session-{i}");
            let file_path = transcripts.path().join(format!("{session_id}.jsonl"));
            write_duplicate_heavy_codex_transcript(&file_path, &session_id, 50);
            let parsed = crate::parser::parse_file(&file_path, false)
                .unwrap()
                .unwrap();
            let mut uncollapsed = parsed.clone();
            uncollapsed.rate_limits_history = parsed
                .rate_limits_history
                .iter()
                .flat_map(expand_uncollapsed)
                .collect();
            store.observe(&file_path, &uncollapsed, generation).unwrap();
        }

        // Total on-disk footprint (main file + WAL sidecar), not just the
        // main file. A raw `PRAGMA wal_checkpoint` from a second connection
        // (WAL mode supports concurrent connections) folds everything
        // committed so far into the main file before the *before*
        // measurement only — this is a fair, deterministic baseline (the
        // 60-session write loop above may or may not have tripped SQLite's
        // own opportunistic auto-checkpoint yet, and forcing one here just
        // removes that timing flakiness; it does not hide anything, since
        // an idle WAL is a state that can legitimately occur on its own).
        //
        // Issue #167: there is deliberately no matching checkpoint before
        // the *after* measurement. Production (`spawn_history_rebuild`)
        // never checkpoints externally either — it calls `store.vacuum()`
        // and then reads `database_footprint()` directly, so this test must
        // do exactly that to measure what a user actually experiences. An
        // earlier version of this test *did* checkpoint here, which papered
        // over the bug this issue reports: `VACUUM` in WAL mode rewrites the
        // entire database *through* the WAL, so without `vacuum()`
        // checkpointing itself, "after" lands in a freshly-regrown WAL and
        // can look larger than "before" even though the main file shrank
        // exactly as claimed — which is precisely what shipped in v0.8.15.
        let checkpoint = |path: &Path| {
            let connection = Connection::open(path).unwrap();
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        };
        checkpoint(&path);
        let footprint_before = store.database_footprint();
        let total_before =
            footprint_before.db_bytes.unwrap_or(0) + footprint_before.wal_bytes.unwrap_or(0);
        assert!(total_before > 0);

        let outcome = store
            .rebuild_from_transcripts(|_done, _total| {}, |_outcome| {}, || false, None)
            .unwrap();
        assert_eq!(outcome.sessions_reparsed, SESSION_COUNT);
        assert!(outcome.after.session_json_bytes < outcome.before.session_json_bytes);

        store.vacuum().unwrap();
        let footprint_after = store.database_footprint();
        let total_after =
            footprint_after.db_bytes.unwrap_or(0) + footprint_after.wal_bytes.unwrap_or(0);
        assert!(
            total_after < total_before,
            "VACUUM must shrink the on-disk footprint after a rebuild shrinks its content, \
             including checkpointing its own WAL growth back down — not just the main file: \
             before={total_before} after={total_after}"
        );
    }

    #[test]
    fn rebuild_benefit_survives_a_subsequent_scan_via_the_scan_cache() {
        // Issue #174: `rebuild_from_transcripts` durably rewrites the
        // history store, but before this fix it never touched the scan
        // cache. A populated cache still held whatever it cached before the
        // rebuild ran, and the very next scan trusts any row whose
        // `(size, mtime_ms)` still matches the file on disk without
        // re-parsing it — so it replayed that stale, uncollapsed content
        // straight back into the ledger through `observe_bulk_batch`, the
        // same write path `store::AppState::reconcile_scanned_batch_if_current`
        // uses for a real bulk scan's batches, undoing the rebuild's entire
        // measured benefit within one scan (2.46 -> 3.30 GB in the field
        // recording). No existing test spanned rebuild-then-scan; this one
        // does: it builds a store plus a populated scan cache from
        // duplicate-heavy transcripts, rebuilds, then runs a scan the same
        // way startup does (`scanner::scan_all` reconciled through
        // `observe_bulk_batch`), and asserts the stored `session_json`
        // bytes are still reduced afterward — not just at the moment the
        // rebuild finished.
        use crate::provider::{ProviderSource, ProviderSourceSet};

        let (_directory, store) = store();
        let transcripts = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache_path = cache_dir.path().join("scan-cache-v2.sqlite3");

        const SESSION_COUNT: usize = 6;
        let seed_generation = store.begin_scan().unwrap();
        let cache = ScanCache::load(&cache_path);
        for i in 0..SESSION_COUNT {
            let session_id = format!("survive-scan-{i}");
            let file_path = transcripts.path().join(format!("{session_id}.jsonl"));
            write_duplicate_heavy_codex_transcript(&file_path, &session_id, 40);

            let fresh = crate::parser::parse_file(&file_path, false)
                .unwrap()
                .unwrap();
            assert_eq!(
                fresh.rate_limits_history.len(),
                1,
                "fixture must collapse through the real (post-#153) parser"
            );

            let mut uncollapsed = fresh.clone();
            uncollapsed.rate_limits_history = fresh
                .rate_limits_history
                .iter()
                .flat_map(expand_uncollapsed)
                .collect();

            // Seed the ledger with the pre-#153 uncollapsed shape, as an
            // earlier scan would have durably written it.
            store
                .observe(&file_path, &uncollapsed, seed_generation)
                .unwrap();

            // Seed the scan cache with the SAME uncollapsed shape, keyed by
            // this file's real, current (size, mtime) — exactly what a
            // pre-rebuild scan would have cached, and what the very next
            // scan still finds unchanged on disk (the rebuild never writes
            // to the transcript files themselves).
            let (size, mtime_ms) = scan_cache::file_stamp(&file_path).unwrap();
            cache.store(&file_path.to_string_lossy(), size, mtime_ms, &uncollapsed);
        }
        cache.finish_scan();

        let before_bytes = store.rebuild_evidence().unwrap().session_json_bytes;

        let rebuild_outcome = store
            .rebuild_from_transcripts(|_, _| {}, |_| {}, || false, Some(&cache))
            .unwrap();
        assert_eq!(rebuild_outcome.sessions_reparsed, SESSION_COUNT);
        assert_eq!(rebuild_outcome.sessions_failed, 0);
        assert_eq!(rebuild_outcome.sessions_missing_transcript, 0);

        let after_rebuild_bytes = store.rebuild_evidence().unwrap().session_json_bytes;
        assert!(
            after_rebuild_bytes < before_bytes,
            "the rebuild alone must shrink stored bytes: before={before_bytes} \
             after_rebuild={after_rebuild_bytes}"
        );

        // The scan that runs on the very next startup: same roots, same
        // scan-cache file, no user action in between — exactly the field
        // recording's "4 minutes later" run. Reconciled through
        // `observe_bulk_batch` directly, the same durable-write call a real
        // bulk scan's batches go through.
        let sources = ProviderSourceSet::try_new([ProviderSource::new(
            codex_provider_id(),
            transcripts.path().to_path_buf(),
            ProviderSourceKind::Live,
        )])
        .unwrap();
        drop(cache);
        let post_rebuild_cache = ScanCache::load(&cache_path);
        let scan_generation = store.begin_scan().unwrap();
        let report = crate::scanner::scan_all(
            &sources,
            Some(post_rebuild_cache),
            |batch| {
                let items: Vec<(&Path, &Session, i64)> = batch
                    .iter()
                    .map(|(path, session)| (path.as_path(), session, scan_generation))
                    .collect();
                store.observe_bulk_batch(&items).unwrap();
            },
            |_, _| {},
        );
        assert_eq!(report.files, SESSION_COUNT);
        // Not just "bytes stayed low" — specifically because the scan hit
        // the cache row this rebuild refreshed, not because a key mismatch
        // silently forced every file through a cold re-parse instead (which
        // would also happen to produce correct output through today's
        // parser and could mask a broken cache key under this same
        // assertion).
        assert_eq!(
            report.cache_hits, SESSION_COUNT as u64,
            "the scan must hit the cache rows the rebuild refreshed, not cold-reparse around them"
        );
        assert_eq!(report.cache_misses, 0);

        let after_scan_bytes = store.rebuild_evidence().unwrap().session_json_bytes;
        assert!(
            after_scan_bytes < before_bytes,
            "the rebuild's reduced footprint must survive the very next scan, not just \
             the moment the rebuild finished: pre_rebuild={before_bytes} \
             post_rebuild={after_rebuild_bytes} post_scan={after_scan_bytes}"
        );
    }

    #[test]
    #[cfg(windows)]
    fn rebuild_deletes_a_differently_cased_stale_scan_cache_row_instead_of_leaving_it() {
        // Construct a source root that resolves to the same file on Windows
        // but reaches the scan cache under a different spelling. Rebuild
        // must remove the stale entry and the next scan must use the fresh one.
        use crate::provider::{ProviderSource, ProviderSourceSet};

        let (_directory, store) = store();
        let transcripts = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache_path = cache_dir.path().join("scan-cache-v2.sqlite3");

        let misconfigured_root = PathBuf::from(transcripts.path().to_string_lossy().to_uppercase());
        assert_ne!(
            misconfigured_root.as_os_str(),
            transcripts.path().as_os_str(),
            "the fixture must actually construct a casing mismatch to be meaningful"
        );

        const SESSION_COUNT: usize = 3;
        let seed_generation = store.begin_scan().unwrap();
        let cache = ScanCache::load(&cache_path);
        let mut misconfigured_paths = Vec::new();
        for i in 0..SESSION_COUNT {
            let session_id = format!("case-mismatch-{i}");
            let file_path = transcripts.path().join(format!("{session_id}.jsonl"));
            write_duplicate_heavy_codex_transcript(&file_path, &session_id, 40);

            let fresh = crate::parser::parse_file(&file_path, false)
                .unwrap()
                .unwrap();
            let mut uncollapsed = fresh.clone();
            uncollapsed.rate_limits_history = fresh
                .rate_limits_history
                .iter()
                .flat_map(expand_uncollapsed)
                .collect();

            store
                .observe(&file_path, &uncollapsed, seed_generation)
                .unwrap();

            // Seed the scan cache exactly as a scan against the
            // misconfigured root would have: the real file's (size,
            // mtime), but a path string carrying the root's wrong casing.
            let misconfigured_path = misconfigured_root.join(format!("{session_id}.jsonl"));
            let (size, mtime_ms) = scan_cache::file_stamp(&file_path).unwrap();
            cache.store(
                &misconfigured_path.to_string_lossy(),
                size,
                mtime_ms,
                &uncollapsed,
            );
            misconfigured_paths.push(misconfigured_path);
        }
        cache.finish_scan();

        // Sanity: the seeded rows are really keyed under the wrong casing,
        // not the one `resolve_scan_cache_key_and_stamp` will resolve.
        let seeded_keys = cache.keys();
        for path in &misconfigured_paths {
            assert!(seeded_keys.contains(&path.to_string_lossy().into_owned()));
        }

        let before_bytes = store.rebuild_evidence().unwrap().session_json_bytes;

        store
            .rebuild_from_transcripts(|_, _| {}, |_| {}, || false, Some(&cache))
            .unwrap();

        let after_rebuild_bytes = store.rebuild_evidence().unwrap().session_json_bytes;
        assert!(
            after_rebuild_bytes < before_bytes,
            "the rebuild alone must shrink stored bytes: before={before_bytes} \
             after_rebuild={after_rebuild_bytes}"
        );

        // The stale, wrongly-cased rows must be gone — not left beside a
        // second, correctly-cased row the sweep wrote instead.
        let remaining_keys = cache.keys();
        for path in &misconfigured_paths {
            assert!(
                !remaining_keys.contains(&path.to_string_lossy().into_owned()),
                "the differently-cased stale row for {path:?} must be deleted by the \
                 sweep, not left beside a second, correctly-cased entry: {remaining_keys:?}"
            );
        }

        // The scan that runs on the very next startup — crucially, against
        // the SAME misconfigured root: nothing about the user's config
        // changed just because a rebuild ran.
        let sources = ProviderSourceSet::try_new([ProviderSource::new(
            codex_provider_id(),
            misconfigured_root.clone(),
            ProviderSourceKind::Live,
        )])
        .unwrap();
        drop(cache);
        let post_rebuild_cache = ScanCache::load(&cache_path);
        let scan_generation = store.begin_scan().unwrap();
        let report = crate::scanner::scan_all(
            &sources,
            Some(post_rebuild_cache),
            |batch| {
                let items: Vec<(&Path, &Session, i64)> = batch
                    .iter()
                    .map(|(path, session)| (path.as_path(), session, scan_generation))
                    .collect();
                store.observe_bulk_batch(&items).unwrap();
            },
            |_, _| {},
        );
        assert_eq!(report.files, SESSION_COUNT);
        assert_eq!(
            report.cache_hits, SESSION_COUNT as u64,
            "the scan should hit the refreshed cache under the canonical path"
        );
        assert_eq!(report.cache_misses, 0);

        let after_scan_bytes = store.rebuild_evidence().unwrap().session_json_bytes;
        assert!(
            after_scan_bytes < before_bytes,
            "a scan against the SAME misconfigured root must not resurrect pre-rebuild \
             uncollapsed content via the stale row: pre_rebuild={before_bytes} \
             post_rebuild={after_rebuild_bytes} post_scan={after_scan_bytes}"
        );
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_rebuild_from_transcripts_cost() {
        // Issue #162's own cost estimate ("~4.7 ms/file... ~21s of CPU for
        // 4,530 files, plus reading roughly 15 GB of source transcripts
        // against the cache's 2 GB") is explicitly flagged as something to
        // measure, not trust. This probe cannot reproduce a real 15 GB /
        // 4,530-file corpus locally — no such corpus exists in this
        // environment, and running against a real ledger is disallowed —
        // but it runs the same real parser and the same
        // `rebuild_from_transcripts` write path this feature actually ships,
        // at a per-file size representative of a real session, so the
        // estimate above can be extrapolated from a measurement instead of
        // trusted outright.
        const FILE_COUNT: usize = 300;
        const TURNS_PER_FILE: usize = 40;

        let transcripts = tempdir().unwrap();
        let directory = tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let store = HistoryStore::open(&path).unwrap();
        let generation = store.begin_scan().unwrap();

        let mut total_source_bytes: u64 = 0;
        let build_started = Instant::now();
        for i in 0..FILE_COUNT {
            let session_id = format!("probe-session-{i}");
            let file_path = transcripts.path().join(format!("{session_id}.jsonl"));
            let mut contents = format!(
                "{{\"timestamp\":\"2026-08-01T00:00:00Z\",\"type\":\"session_meta\",\
                 \"payload\":{{\"id\":\"{session_id}\",\"timestamp\":\"2026-08-01T00:00:00Z\"}}}}\n"
            );
            for turn in 0..TURNS_PER_FILE {
                let minute = turn % 60;
                let input = 100 * (turn + 1);
                let total = 150 * (turn + 1);
                contents.push_str(&format!(
                    "{{\"timestamp\":\"2026-08-01T00:{minute:02}:00Z\",\"type\":\"turn_context\",\
                     \"payload\":{{\"turn_id\":\"turn-{turn}\",\"model\":\"gpt-5.5\"}}}}\n"
                ));
                contents.push_str(&format!(
                    "{{\"timestamp\":\"2026-08-01T00:{minute:02}:01Z\",\"type\":\"event_msg\",\
                     \"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":\
                     {{\"input_tokens\":{input},\"cached_input_tokens\":0,\"output_tokens\":50,\
                     \"reasoning_output_tokens\":0,\"total_tokens\":{total}}},\"last_token_usage\":\
                     {{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":50,\
                     \"reasoning_output_tokens\":0,\"total_tokens\":150}},\"model_context_window\":\
                     128000}},\"rate_limits\":{{\"limit_id\":\"codex\",\"primary\":{{\"used_percent\":\
                     10.0,\"window_minutes\":300,\"resets_at\":1784998800}},\"secondary\":\
                     {{\"used_percent\":5.0,\"window_minutes\":10080,\"resets_at\":1785603600}}}}}}}}\n"
                ));
                contents.push_str(&format!(
                    "{{\"timestamp\":\"2026-08-01T00:{minute:02}:02Z\",\"type\":\"response_item\",\
                     \"payload\":{{\"type\":\"function_call\",\"name\":\"shell\",\"arguments\":\
                     \"{{\\\"command\\\":[\\\"echo\\\",\\\"hello from turn {turn}\\\"]}}\",\
                     \"call_id\":\"call-{turn}\"}}}}\n"
                ));
            }
            total_source_bytes += contents.len() as u64;
            std::fs::write(&file_path, &contents).unwrap();
            let parsed = crate::parser::parse_file(&file_path, false)
                .unwrap()
                .unwrap();
            store.observe(&file_path, &parsed, generation).unwrap();
        }
        let build_elapsed = build_started.elapsed();

        let mut sessions_rewritten = 0usize;
        let rebuild_started = Instant::now();
        let outcome = store
            .rebuild_from_transcripts(
                |_done, _total| {},
                |_outcome| sessions_rewritten += 1,
                || false,
                None,
            )
            .unwrap();
        let rebuild_elapsed = rebuild_started.elapsed();

        let vacuum_started = Instant::now();
        store.vacuum().unwrap();
        let vacuum_elapsed = vacuum_started.elapsed();

        assert_eq!(outcome.sessions_reparsed, FILE_COUNT);
        assert_eq!(sessions_rewritten, FILE_COUNT);

        let ms_per_file = rebuild_elapsed.as_secs_f64() * 1_000.0 / FILE_COUNT as f64;
        let mb_total = total_source_bytes as f64 / (1024.0 * 1024.0);
        let mb_per_sec = mb_total / rebuild_elapsed.as_secs_f64().max(0.000_001);

        println!(
            "probe_rebuild_from_transcripts_cost: {FILE_COUNT} files, {mb_total:.2} MB source, \
             seed-build {build_elapsed:.2?}, rebuild {rebuild_elapsed:.2?} \
             ({ms_per_file:.3} ms/file, {mb_per_sec:.1} MB/s), vacuum {vacuum_elapsed:.2?}"
        );
        println!(
            "extrapolated to 4,530 files at this measured ms/file: {:.1}s CPU \
             (issue #162's own estimate: ~21s)",
            ms_per_file * 4_530.0 / 1_000.0
        );
    }
}
#[cfg(test)]
mod transcript_source_tests {
    use super::HistoryStore;
    use std::io::Write;

    fn synthetic(id: &str) -> crate::model::Session {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00Z\"}}}}").unwrap();
        crate::parser::parse_file(file.path(), false)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn source_lookup_is_bounded_and_displaced_paths_are_not_owned_by_retained_session() {
        let root = tempfile::tempdir().unwrap();
        let history = HistoryStore::open(&root.path().join("history.sqlite")).unwrap();
        assert!(history
            .transcript_sources("codex:thread:unknown")
            .unwrap()
            .is_none());
        let old = synthetic("old");
        let path = root.path().join("source.jsonl");
        let first = history.observe(&path, &old, 1).unwrap();
        let before = history.transcript_sources(&first.key).unwrap().unwrap();
        assert_eq!(before.locations.len(), 1);
        assert_eq!(before.locations[0].identity, "codex:thread:old");
        let new = history.observe(&path, &synthetic("new"), 1).unwrap();
        assert!(history
            .transcript_sources(&first.key)
            .unwrap()
            .unwrap()
            .locations
            .is_empty());
        assert_eq!(
            history
                .transcript_sources(&new.key)
                .unwrap()
                .unwrap()
                .locations
                .len(),
            1
        );
        for index in 0..12 {
            history
                .observe(
                    &root.path().join(format!("duplicate-{index}.jsonl")),
                    &old,
                    1,
                )
                .unwrap();
        }
        let limited = history.transcript_sources(&first.key).unwrap().unwrap();
        assert_eq!(limited.locations.len(), 8);
        assert!(limited.limited);
    }

    #[test]
    fn observe_syncs_facts_when_ledger_dirty_even_if_snapshot_hash_matches() {
        use crate::model::{TokenHistoryPoint, TokenTotals};
        use std::path::PathBuf;
        let dir = tempfile::tempdir().unwrap();
        let store = super::HistoryStore::open(&dir.path().join("history.sqlite3")).unwrap();
        let path = PathBuf::from("synthetic/codex/dirty.jsonl");
        let mut p = crate::parser::SessionParser::new(path.clone(), false);
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"dirty-1","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","model":"gpt-5.4"}}"#).unwrap();
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15},"last_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}}"#).unwrap();
        let mut s = p.session.unwrap();
        store.observe(&path, &s, 1).unwrap();
        // Advance snapshot via update_snapshot (sets ledger_dirty = 1 without writing facts).
        s.tokens_history.push(TokenHistoryPoint {
            timestamp: "2026-01-01T00:01:00Z".parse().unwrap(),
            model: Some("gpt-5.4".into()),
            service_tier: None,
            request_input_tokens: Some(20),
            total_tokens: 40,
            delta: TokenTotals {
                input_tokens: 20,
                output_tokens: 5,
                total_tokens: 25,
                ..Default::default()
            },
        });
        s.tokens_total.input_tokens += 20;
        s.tokens_total.output_tokens += 5;
        s.tokens_total.total_tokens += 25;
        store.update_snapshot(&s).unwrap();
        assert_eq!(store.dirty_session_keys().unwrap().len(), 1);
        // Observe with identical snapshot hash must still sync facts before clearing ledger_dirty.
        store.observe(&path, &s, 2).unwrap();
        assert!(store.dirty_session_keys().unwrap().is_empty());
        assert_eq!(store.stats().unwrap().token_events, 2);
    }

    #[test]
    fn duplicate_event_key_collision_does_not_double_count_rollups() {
        use std::path::PathBuf;
        let dir = tempfile::tempdir().unwrap();
        let store = super::HistoryStore::open(&dir.path().join("history.sqlite3")).unwrap();
        let path = PathBuf::from("synthetic/codex/collide.jsonl");
        let mut p = crate::parser::SessionParser::new(path.clone(), false);
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"collide-1","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","model":"gpt-5.4"}}"#).unwrap();
        p.apply_line(r#"{"timestamp":"2026-01-01T00:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15},"last_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}}"#).unwrap();
        let mut s = p.session.unwrap();
        store.observe(&path, &s, 1).unwrap();
        // Append an exact duplicate event (same event_key).
        let dup = s.tokens_history[0].clone();
        s.tokens_history.push(dup);
        store.observe(&path, &s, 2).unwrap();
        let conn = store.connection().unwrap();
        let fact_sum: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(total_tokens), 0) FROM durable_token_events",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let rollup_sum: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(total_tokens), 0) FROM rollup_token_totals",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fact_sum, rollup_sum);
        assert_eq!(rollup_sum, 15);
    }
}
