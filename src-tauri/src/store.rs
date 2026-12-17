use crate::config_events::ConfigWatcherHandle;
use crate::correlation::ExternalEvent;
use crate::history_store::HistoryStore;
use crate::history_store::RollupRebuildOutcome;
use crate::model::{ResidentSession, Session, SessionSummary, SourceAvailability};
use crate::scanner::ScanReport;
use crate::watcher::WatcherHandle;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

const MAX_EXTERNAL_EVENTS: usize = 10_000;

/// Instrumentation for the one lock a bulk scan's writers actually contend
/// on (issue #182).
///
/// The peak startup footprint is set during `bulk_scan_parallel` — 1,491 MB
/// in the field, 85% of it Rust heap — and there are two live explanations:
/// workers queued on this lock holding their batches alive, or a simple
/// bytes-in-flight window. They imply opposite fixes, and nothing recorded
/// so far can separate them, because **there was no instrumentation of this
/// lock at all**. The only measured lock, `cache_lookup_sql_ms`, is on the
/// read path.
///
/// Recording wait time, how many workers were waiting, and how much was
/// allocated while holding it makes the queue model falsifiable: it predicts
/// the peak tracks the waiter histogram and scales with batch size, while
/// the in-flight-window model predicts it tracks bytes and flattens once the
/// window saturates.
///
/// All relaxed atomics on a path that already takes a mutex — the ordering
/// between these counters and anything else is not load-bearing, and they
/// must not add a second synchronization point to the thing being measured.
#[derive(Debug, Default)]
pub struct ScanWriteLockStats {
    /// Batches that acquired the lock.
    acquisitions: AtomicU64,
    /// Summed wait time across all acquisitions, in microseconds.
    wait_total_us: AtomicU64,
    /// Longest single wait, in microseconds.
    wait_max_us: AtomicU64,
    /// Most workers observed waiting for the lock at once, including the one
    /// that was about to acquire it.
    max_waiters: AtomicUsize,
    /// Workers currently waiting or holding.
    waiting_now: AtomicUsize,
    /// Summed time the lock was actually held, in microseconds.
    held_total_us: AtomicU64,
    /// Summed heap growth measured while holding the lock. Only meaningful
    /// when heap tracking is enabled; `in_lock_alloc_measured` says whether
    /// any sample contributed.
    in_lock_alloc_bytes: AtomicU64,
    in_lock_alloc_measured: AtomicBool,
}

impl ScanWriteLockStats {
    pub fn reset(&self) {
        self.acquisitions.store(0, Ordering::Relaxed);
        self.wait_total_us.store(0, Ordering::Relaxed);
        self.wait_max_us.store(0, Ordering::Relaxed);
        self.max_waiters.store(0, Ordering::Relaxed);
        // `waiting_now` is deliberately not reset: a scan superseded
        // mid-batch can still have a worker inside the lock, and zeroing a
        // live count would make the next scan's `max_waiters` wrong.
        self.held_total_us.store(0, Ordering::Relaxed);
        self.in_lock_alloc_bytes.store(0, Ordering::Relaxed);
        self.in_lock_alloc_measured.store(false, Ordering::Relaxed);
    }

    /// Snapshot for the caller's metric, as `(key, value)` metadata pairs.
    pub fn metadata(&self) -> Vec<(String, String)> {
        let acquisitions = self.acquisitions.load(Ordering::Relaxed);
        let measured = self.in_lock_alloc_measured.load(Ordering::Relaxed);
        vec![
            ("acquisitions".into(), acquisitions.to_string()),
            (
                "wait_total_ms".into(),
                format!(
                    "{:.3}",
                    self.wait_total_us.load(Ordering::Relaxed) as f64 / 1_000.0
                ),
            ),
            (
                "wait_max_ms".into(),
                format!(
                    "{:.3}",
                    self.wait_max_us.load(Ordering::Relaxed) as f64 / 1_000.0
                ),
            ),
            (
                "held_total_ms".into(),
                format!(
                    "{:.3}",
                    self.held_total_us.load(Ordering::Relaxed) as f64 / 1_000.0
                ),
            ),
            (
                "max_waiters".into(),
                self.max_waiters.load(Ordering::Relaxed).to_string(),
            ),
            (
                "in_lock_alloc_bytes".into(),
                // Absent rather than a fabricated 0: heap tracking is off by
                // default, and a 0 would read as "allocated nothing in the
                // lock" — the opposite of what it means here.
                if measured {
                    self.in_lock_alloc_bytes.load(Ordering::Relaxed).to_string()
                } else {
                    "unavailable".into()
                },
            ),
        ]
    }
}

/// Records how long the scan write lock was held, and how much heap grew
/// while holding it, on every exit path (issue #182).
struct ScanWriteLockHold<'a> {
    stats: &'a ScanWriteLockStats,
    started: std::time::Instant,
    heap_on_entry: Option<u64>,
}

impl Drop for ScanWriteLockHold<'_> {
    fn drop(&mut self) {
        self.stats
            .held_total_us
            .fetch_add(self.started.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let Some(entry) = self.heap_on_entry {
            // Saturating: another thread's frees can leave the reading lower
            // than on entry, and this counter is "growth attributable to
            // work under the lock", not a signed delta.
            let growth = crate::memory::heap_allocated_bytes_raw().saturating_sub(entry);
            self.stats
                .in_lock_alloc_bytes
                .fetch_add(growth, Ordering::Relaxed);
            self.stats
                .in_lock_alloc_measured
                .store(true, Ordering::Relaxed);
        }
    }
}

/// The two writers that rewrite durable session snapshots, and so must not
/// run at the same time (issue #176). Both are tracked in one lock so a
/// check-then-set is a single atomic step.
#[derive(Debug, Default, Clone, Copy)]
struct DurableWriters {
    /// Count of active bulk scans (`commands::spawn_scan`) writing session snapshots.
    active_scans: usize,
    /// Issue #162's history rebuild is re-parsing and rewriting the archive.
    rebuild: bool,
}

/// Which writer a [`DurableWriteGuard`] holds the durable-write path for.
#[derive(Debug, Clone, Copy)]
enum DurableWriter {
    Scan,
    Rebuild,
}

/// RAII reservation of the durable-write path, from
/// [`AppState::try_begin_rebuild`] or
/// [`AppState::begin_scan_after_any_rebuild`].
///
/// Holding the `Arc` rather than borrowing keeps this usable from the
/// background threads both writers run on, and makes release automatic on
/// every exit path they have: the scan thread returns early whenever its
/// generation is superseded, the rebuild thread returns early when the
/// archive is unavailable, and either could panic. A flag cleared only on
/// the success path would leave the app refusing every later rebuild until
/// restart.
pub struct DurableWriteGuard {
    state: Arc<AppState>,
    writer: DurableWriter,
}

/// Hand-written rather than derived: the guard holds an `Arc<AppState>`,
/// which is not `Debug`. Naming the writer is all a failing assertion on a
/// `Result<DurableWriteGuard, String>` needs.
impl std::fmt::Debug for DurableWriteGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DurableWriteGuard")
            .field("writer", &self.writer)
            .finish_non_exhaustive()
    }
}

impl Drop for DurableWriteGuard {
    fn drop(&mut self) {
        self.state.release_durable_writer(self.writer);
    }
}

/// Durable-history archive lifecycle (#116). `AppState::new()` used to open
/// and migrate the archive synchronously before Tauri's `.setup()` ran,
/// which meant a chained schema migration on an existing install completed
/// before any window existed. It now starts `Pending` and
/// `commands::spawn_history_open` resolves it to `Ready`/`Unavailable` on a
/// background thread, so a window can appear immediately.
///
/// `Pending` is a distinct state from `Unavailable`, deliberately: treating
/// it as "unavailable" would make every accounting query fall back to
/// whatever the in-memory scan has managed to observe so far (itself gated
/// behind this same readiness signal, see `spawn_scan`) and report it as
/// though it were complete. `commands::sessions_in_ranges` — the accounting
/// authority — checks this explicitly and returns an honest "still
/// preparing" error instead.
#[derive(Clone)]
enum HistoryReadiness {
    Pending,
    Ready(Arc<HistoryStore>),
    Unavailable,
}

/// The serializable shape of [`HistoryReadiness`], for IPC status reporting
/// (`commands::get_history_status`, `commands::sessions_in_ranges`). Never
/// carries the store itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryReadinessKind {
    Pending,
    Ready,
    Unavailable,
}

impl From<&HistoryReadiness> for HistoryReadinessKind {
    fn from(value: &HistoryReadiness) -> Self {
        match value {
            HistoryReadiness::Pending => Self::Pending,
            HistoryReadiness::Ready(_) => Self::Ready,
            HistoryReadiness::Unavailable => Self::Unavailable,
        }
    }
}

/// Snapshot of the durable-history migration's most recently reported step,
/// retained so `commands::get_history_status` can answer correctly for a
/// listener that attaches after progress events have already fired — mirrors
/// `ScanStatus`'s "call once on mount, then follow events" contract (#116).
#[derive(Debug, Clone)]
pub struct HistoryStepSnapshot {
    pub step: String,
    pub step_index: u32,
    pub step_total: u32,
    pub items_done: Option<usize>,
    pub items_total: Option<usize>,
    pub elapsed_ms: Option<u64>,
}

/// Coarse phase of an issue #162 history rebuild. Serializes directly as
/// this event/command payload's phase field — unlike `HistoryReadiness`,
/// nothing here carries non-serializable content, so there is no need for a
/// separate internal-vs-wire pair the way `HistoryReadiness`/
/// `HistoryReadinessKind` split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRebuildPhase {
    #[default]
    Idle,
    Running,
    /// Re-parsing finished; `VACUUM` and its post-checkpoint (issue #167;
    /// see `HistoryStore::vacuum`) are in progress. SQLite reports no
    /// per-page progress for either, so this phase has no `done`/`total`
    /// of its own — it exists so a multi-minute silent tail on a
    /// multi-gigabyte file still reads as "working", not "hung".
    Vacuuming,
    Complete,
    Cancelled,
    Failed,
}

/// Snapshot of issue #162's history-rebuild progress, retained so
/// `commands::get_history_rebuild_status` can answer a listener that attaches
/// after "history-rebuild-progress" events have already fired — mirrors
/// [`HistoryStepSnapshot`]'s "call once on mount, then follow events"
/// contract. Serializes directly as both that command's return value and the
/// "history-rebuild-progress" event payload. The evidence fields (everything
/// from `sessions_reparsed` down) are only ever `Some` once `phase` reaches
/// `Complete`/`Cancelled`/`Failed`; see `commands::spawn_history_rebuild`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct HistoryRebuildSnapshot {
    pub phase: HistoryRebuildPhase,
    pub done: usize,
    pub total: usize,
    pub elapsed_ms: Option<u64>,
    pub error: Option<String>,
    pub sessions_reparsed: Option<usize>,
    pub sessions_missing_transcript: Option<usize>,
    pub sessions_failed: Option<usize>,
    pub rate_limit_points_before: Option<usize>,
    pub rate_limit_points_after: Option<usize>,
    pub session_json_bytes_before: Option<u64>,
    pub session_json_bytes_after: Option<u64>,
    /// Total on-disk footprint — main database file **plus** its `-wal`
    /// sidecar (issue #167), from `DatabaseFootprint::total_bytes`. Reporting
    /// only the main file let a rebuild that grew the WAL from 156 MB to
    /// 2.47 GB claim success while the machine was 1.4 GB worse off; this is
    /// the number that would have shown that honestly.
    pub file_size_before: Option<u64>,
    pub file_size_after: Option<u64>,
}

/// The most recently completed bulk/incremental scan's per-provider counters,
/// retained for the provider diagnostics report (issue #39). This is a plain
/// cache of the last `ScanReport`; it is never a source of truth and is
/// overwritten by the next scan.
#[derive(Debug, Clone)]
pub struct ScanSummary {
    pub completed_at: DateTime<Utc>,
    pub report: ScanReport,
}

#[derive(Debug)]
struct PathSessionState {
    generation: u64,
    storage_id: String,
    watcher_touched: bool,
    /// A remove event in this generation. Keep the path entry as a tombstone
    /// so an already-parsed bulk-scan callback cannot resurrect it.
    removed: bool,
}

/// A durable reconciliation result. `displaced` is populated when one source
/// path was reassigned to a distinct logical transcript, allowing callers to
/// update the old session's source availability immediately.
#[derive(Debug, Clone)]
pub struct ReconciledSession {
    pub session: Session,
    pub displaced: Option<Session>,
}

pub struct ExternalEventStore {
    events: VecDeque<ExternalEvent>,
    ids: HashSet<String>,
}

impl ExternalEventStore {
    fn new(events: Vec<ExternalEvent>) -> Self {
        let mut store = Self {
            events: VecDeque::with_capacity(MAX_EXTERNAL_EVENTS),
            ids: HashSet::with_capacity(MAX_EXTERNAL_EVENTS),
        };
        store.extend(events);
        store
    }

    fn extend(&mut self, events: impl IntoIterator<Item = ExternalEvent>) {
        for event in events {
            if !self.ids.insert(event.id.clone()) {
                continue;
            }
            self.events.push_back(event);
            while self.events.len() > MAX_EXTERNAL_EVENTS {
                if let Some(removed) = self.events.pop_front() {
                    self.ids.remove(&removed.id);
                }
            }
        }
    }

    fn snapshot(&self) -> Vec<ExternalEvent> {
        self.events.iter().cloned().collect()
    }
}

pub struct AppState {
    /// Sessions are keyed by their local durable storage ID, never by a
    /// provider's mutable/reused transcript ID. Holds a resident *summary*
    /// of each session (issue #139), not the full content — full sessions
    /// are loaded on demand from the ledger via [`Self::full_session`]/
    /// [`Self::full_sessions`]. Full sessions used to be kept resident here
    /// permanently, which is what drove startup hydration time and steady-
    /// state memory before this change.
    pub sessions: DashMap<String, Arc<ResidentSession>>,
    /// Full session content for exactly the sessions that cannot be trusted
    /// to come back correctly from a fresh ledger read on demand (issue
    /// #139): either this specific session's last durable persist failed
    /// (mirrors `ledger_stale`), or the durable archive is not `Ready` at
    /// all (`Pending`/`Unavailable`) so there is no ledger to read from in
    /// the first place. Both are expected-rare in the `Ready` steady state;
    /// `Unavailable` is the one case where this can grow to the whole
    /// corpus — the same full-residency cost this issue removes from the
    /// common case, kept only because there is genuinely no other durable
    /// source of full content once the archive can never open this run.
    /// Cleared per key the moment a subsequent durable write for that key
    /// succeeds; see [`Self::resident_from_live_parse`].
    full_session_fallback: DashMap<String, Arc<Session>>,
    /// Long-lived local archive lifecycle (#116): `Pending` until
    /// `commands::spawn_history_open` resolves it. A failure to open it
    /// leaves live parsing available, but is logged rather than silently
    /// treated as a cache. Use [`AppState::history_ready`] /
    /// [`AppState::history_readiness`] rather than matching this directly.
    history: Mutex<HistoryReadiness>,
    /// Blocks `wait_for_history_ready` callers until `history` leaves
    /// `Pending`.
    history_ready_cv: Condvar,
    /// The migration's most recently reported step, for `get_history_status`.
    last_history_step: Mutex<Option<HistoryStepSnapshot>>,
    pub history_failure: Mutex<Option<crate::history_store::HistoryFailure>>,
    /// The durable-store generation currently associated with the active
    /// bulk scan. Watcher writes use it when available so a file created
    /// after scan discovery cannot be marked missing at scan completion.
    history_scan_generation: AtomicI64,
    pub scanned: AtomicBool,
    /// Files processed / discovered by the current bulk scan, for the UI's
    /// startup progress indicator.
    pub scan_done: AtomicUsize,
    pub scan_total: AtomicUsize,
    /// Duration of the last completed scan in ms (0 = none yet).
    pub scan_elapsed_ms: AtomicU64,
    /// Why the current/last scan's cache could not be treated as fully warm;
    /// None for an ordinary warm scan. Set once the cache is opened, before
    /// the scan's progress events start firing.
    pub cold_reason: Mutex<Option<crate::scan_cache::ColdReason>>,
    /// Which of the two writers that rewrite durable session snapshots — the
    /// bulk scan and issue #162's history rebuild — is currently running.
    ///
    /// Both write to `durable_sessions`, so letting them overlap makes the
    /// final state depend on interleaving: a scan replaying a cached
    /// pre-#153 session can land after a rebuild has written the collapsed
    /// one for the same key (issue #176 — the concurrent counterpart of
    /// #174, which was the same defect across sequential launches). It also
    /// invalidates the rebuild's own before/after byte evidence, since a
    /// concurrent scan is mutating the thing being measured.
    ///
    /// Guarded by a mutex plus [`AppState::durable_writers_cv`] rather than
    /// two atomics: "is a scan running, and if not mark a rebuild as
    /// running" has to be one atomic step, or both writers can pass their
    /// own check before either sets its flag.
    durable_writers: Mutex<DurableWriters>,
    /// Wakes [`AppState::begin_scan_after_any_rebuild`] when a rebuild ends.
    durable_writers_cv: Condvar,
    /// Polled once per session by the rebuild's background thread; set by
    /// `commands::cancel_history_rebuild`. Reset before each rebuild starts.
    pub rebuild_cancel_requested: AtomicBool,
    /// The rebuild's most recently reported status, for
    /// `commands::get_history_rebuild_status` to answer a listener that
    /// attaches after "history-rebuild-progress" events already fired —
    /// mirrors `last_history_step`'s role for `get_history_status`.
    rebuild_status: Mutex<HistoryRebuildSnapshot>,
    /// Identifies the configuration generation allowed to publish scan work.
    pub scan_generation: AtomicU64,
    /// Identifies the instruction-inventory scan allowed to publish results.
    instruction_scan_generation: AtomicU64,
    pub(crate) backup_search: Arc<crate::backup_discovery::BackupSearch>,
    /// Serializes configuration transitions so watcher/scan generations cannot interleave.
    pub config_transition: Mutex<()>,
    /// Serializes confirmed purge with resident publication. SQL tombstones
    /// reject ingestion; this gate closes the commit-to-publication race.
    history_publication: Mutex<()>,
    history_exclusions: Mutex<crate::history_store::ExclusionCache>,
    pub pending_purge: Mutex<Option<crate::history_store::PurgePreview>>,
    /// Contention measurements for `config_transition` during a bulk scan
    /// (issue #182). See [`ScanWriteLockStats`].
    pub scan_write_lock: ScanWriteLockStats,
    pub watcher: Mutex<Option<WatcherHandle>>,
    pub config_watcher: Mutex<Option<ConfigWatcherHandle>>,
    instruction_paths: Mutex<HashSet<String>>,
    session_paths: DashMap<String, PathSessionState>,
    transcript_observations: DashMap<String, (u64, String)>,
    /// Storage ids whose most recent history-store persist failed: their
    /// ledger rows may be stale or absent, so ledger-backed aggregation must
    /// compute exactly these sessions from in-memory history instead.
    /// Cleared per id on the next successful persist.
    ledger_stale: DashMap<String, ()>,
    /// Storage ids a bulk scan durably persisted via
    /// [`HistoryStore::observe_bulk`] (issue #132) without also updating
    /// their `rollup_*` rows — the facts are correct and committed, but the
    /// ledger's rollup-backed range aggregation for exactly these sessions
    /// would under-report until the deferred rebuild runs. Distinct from
    /// `ledger_stale` (a genuine persist *failure*, cleared only by a
    /// successful re-persist): this set is cleared wholesale by
    /// [`Self::mark_rollups_rebuilt`] once `rebuild_rollups_if_stale`
    /// completes, and never needs to survive a restart — a crash before that
    /// rebuild is instead caught by `HistoryStore::open`'s own durable
    /// `rollups_stale` marker, which rebuilds before this process can ever
    /// read a rollup row again. See [`Self::ledger_is_stale`].
    rollup_deferred_stale: DashMap<String, ()>,
    pub external_events: Mutex<ExternalEventStore>,
    pub performance: crate::performance::PerformanceRecorder,
    pub tray: Mutex<Option<crate::tray::TrayState>>,
    pub tray_available: AtomicBool,
    /// Per-provider counters from the most recently completed scan, read by
    /// the on-demand provider diagnostics report. Never populated eagerly
    /// beyond the scan that already runs at startup/config-save.
    last_scan_report: Mutex<Option<ScanSummary>>,
    /// Bumped every time `sessions` gains a new/replaced entry or an
    /// existing one's availability changes (issue #128). `quota_snapshots`
    /// compares this against the value it last recomputed from instead of
    /// diffing session content, mirroring how `scan_generation` gates scan
    /// publication rather than re-deriving "did anything change".
    sessions_generation: AtomicU64,
    /// Cached `quota_store::QuotaStoreFile`, loaded from disk once and kept
    /// current only by [`Self::set_quota_store`] (`commands::set_quota_config`'s
    /// write path) rather than reloaded from disk on every
    /// `get_quota_snapshots` call (issue #128).
    quota_store_cache: Mutex<Option<Arc<crate::quota_store::QuotaStoreFile>>>,
    /// Cached `get_quota_snapshots` output; see [`crate::quota::QuotaSnapshotCache`]
    /// (issue #128).
    quota_snapshot_cache: crate::quota::QuotaSnapshotCache,
    pub attention: crate::attention::AttentionService,
    pub ambient: Mutex<crate::ambient::Runtime>,
    pub live_quota: Arc<crate::quota_accounts::LiveQuotaService>,
    pub provider_status: Arc<crate::provider_status::ProviderStatusService>,
    pub(crate) quota_evaluation: Mutex<()>,
    /// Incrementally maintained per-provider rate-limit points/credit
    /// observations feeding [`Self::quota_snapshots`]'s recompute path
    /// (issue #131); see [`crate::quota::QuotaPointsIndex`]. Every
    /// `sessions`-mutation site in this file calls `update_session`
    /// alongside `touch_sessions_generation`.
    quota_points_index: crate::quota::QuotaPointsIndex,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
            full_session_fallback: DashMap::new(),
            history: Mutex::new(HistoryReadiness::Pending),
            history_ready_cv: Condvar::new(),
            last_history_step: Mutex::new(None),
            history_failure: Mutex::new(None),
            history_scan_generation: AtomicI64::new(0),
            scanned: AtomicBool::new(false),
            scan_done: AtomicUsize::new(0),
            scan_total: AtomicUsize::new(0),
            scan_elapsed_ms: AtomicU64::new(0),
            cold_reason: Mutex::new(None),
            durable_writers: Mutex::new(DurableWriters::default()),
            durable_writers_cv: Condvar::new(),
            rebuild_cancel_requested: AtomicBool::new(false),
            rebuild_status: Mutex::new(HistoryRebuildSnapshot::default()),
            // Startup watcher events and the initial bulk scan share generation 1.
            scan_generation: AtomicU64::new(1),
            instruction_scan_generation: AtomicU64::new(0),
            backup_search: Arc::new(crate::backup_discovery::BackupSearch::default()),
            config_transition: Mutex::new(()),
            history_publication: Mutex::new(()),
            history_exclusions: Mutex::new(
                HistoryStore::default_path()
                    .map(crate::history_store::ExclusionCache::at)
                    .unwrap_or_else(|_| crate::history_store::ExclusionCache::unavailable()),
            ),
            pending_purge: Mutex::new(None),
            scan_write_lock: ScanWriteLockStats::default(),
            watcher: Mutex::new(None),
            config_watcher: Mutex::new(None),
            instruction_paths: Mutex::new(HashSet::new()),
            session_paths: DashMap::new(),
            transcript_observations: DashMap::new(),
            ledger_stale: DashMap::new(),
            rollup_deferred_stale: DashMap::new(),
            external_events: Mutex::new(ExternalEventStore::new(
                crate::config_events::load_events(),
            )),
            performance: crate::performance::PerformanceRecorder::default(),
            tray: Mutex::new(None),
            tray_available: AtomicBool::new(false),
            last_scan_report: Mutex::new(None),
            sessions_generation: AtomicU64::new(0),
            quota_store_cache: Mutex::new(None),
            quota_snapshot_cache: crate::quota::QuotaSnapshotCache::new(),
            attention: crate::attention::AttentionService::open_default(),
            ambient: Mutex::new(crate::ambient::Runtime::default()),
            live_quota: Arc::new(crate::quota_accounts::LiveQuotaService::default()),
            provider_status: Arc::new(crate::provider_status::ProviderStatusService::default()),
            quota_evaluation: Mutex::new(()),
            quota_points_index: crate::quota::QuotaPointsIndex::new(),
        }
    }

    /// The archive when it is reachable (`Ready`); `None` while it is still
    /// opening (`Pending`) or is genuinely unavailable (`Unavailable`).
    /// Every call site that used to match `Option<Arc<HistoryStore>>`
    /// directly now goes through this, so `Pending` degrades exactly like
    /// `Unavailable` did before #116 — never like a full archive.
    pub fn history_ready(&self) -> Option<Arc<HistoryStore>> {
        match &*self.history.lock().unwrap() {
            HistoryReadiness::Ready(store) => Some(store.clone()),
            HistoryReadiness::Pending | HistoryReadiness::Unavailable => None,
        }
    }

    /// The archive's current lifecycle state, for status reporting
    /// (`commands::get_history_status`) and for the one caller that must
    /// tell `Pending` apart from `Unavailable` rather than treating both as
    /// "no archive" — `commands::sessions_in_ranges`, the ledger accounting
    /// authority (#116).
    pub fn history_readiness(&self) -> HistoryReadinessKind {
        HistoryReadinessKind::from(&*self.history.lock().unwrap())
    }

    /// Blocks the calling thread until the archive has left `Pending`.
    /// `commands::spawn_scan`'s background thread calls this before its
    /// first `observe()`, preserving the ordering `AppState::new()` used to
    /// guarantee synchronously before #116: every archived session is
    /// hydrated into `sessions` (by [`Self::set_history_ready`]) before a
    /// bulk scan can publish its first result, so the scan can never race
    /// `hydrate_history`'s wholesale overwrite of the in-memory map.
    pub fn wait_for_history_ready(&self) -> HistoryReadinessKind {
        let guard = self.history.lock().unwrap();
        let guard = self
            .history_ready_cv
            .wait_while(guard, |state| matches!(state, HistoryReadiness::Pending))
            .unwrap();
        HistoryReadinessKind::from(&*guard)
    }

    /// Reserves the durable-write path for issue #162's history rebuild,
    /// refusing rather than waiting.
    ///
    /// Refuses when a bulk scan is running (issue #176): the two would
    /// interleave writes to the same `durable_sessions` rows, and the
    /// rebuild's before/after byte evidence would be measuring a ledger
    /// another writer is concurrently changing. Refuses a second rebuild for
    /// the reason it always did — two rebuilds against one connection.
    ///
    /// The returned guard releases the reservation when dropped, so a
    /// rebuild thread that returns early, is cancelled, or panics cannot
    /// leave the app permanently unable to start another one. The `Err` is
    /// surfaced verbatim by `SettingsView`, so it is written for a user.
    pub fn try_begin_rebuild(self: &Arc<Self>) -> Result<DurableWriteGuard, String> {
        let mut writers = self.durable_writers.lock().unwrap();
        if writers.rebuild {
            return Err("a history rebuild is already running".into());
        }
        if writers.active_scans > 0 {
            return Err(
                "a session scan is running; wait for it to finish, then start the rebuild".into(),
            );
        }
        writers.rebuild = true;
        Ok(DurableWriteGuard {
            state: Arc::clone(self),
            writer: DurableWriter::Rebuild,
        })
    }

    /// Reserves the durable-write path for a bulk scan, waiting out any
    /// in-flight rebuild rather than refusing.
    ///
    /// The asymmetry with [`Self::try_begin_rebuild`] is deliberate. A
    /// rebuild is user-triggered from Settings, so refusing it gives a
    /// person an immediate, honest answer they can act on. A scan is
    /// automatic — startup, and every settings change that alters the
    /// source roots — so refusing one would silently drop the work that
    /// makes a configuration change take effect. Waiting defers it instead,
    /// mirroring how the same thread already waits out
    /// [`Self::wait_for_history_ready`].
    ///
    /// Only a rebuild is waited for; two scans never overlap by
    /// construction, since `scan_generation` already supersedes the older
    /// one. There is no deadlock: a rebuild never waits for a scan.
    pub fn begin_scan_after_any_rebuild(self: &Arc<Self>) -> DurableWriteGuard {
        let writers = self.durable_writers.lock().unwrap();
        let mut writers = self
            .durable_writers_cv
            .wait_while(writers, |writers| writers.rebuild)
            .unwrap();
        writers.active_scans += 1;
        DurableWriteGuard {
            state: Arc::clone(self),
            writer: DurableWriter::Scan,
        }
    }

    fn release_durable_writer(&self, writer: DurableWriter) {
        let mut writers = self.durable_writers.lock().unwrap();
        match writer {
            DurableWriter::Scan => writers.active_scans = writers.active_scans.saturating_sub(1),
            DurableWriter::Rebuild => writers.rebuild = false,
        }
        drop(writers);
        self.durable_writers_cv.notify_all();
    }

    /// Resolves `Pending` to `Ready`/`Unavailable`. The only caller is
    /// `commands::spawn_history_open`'s background thread, exactly once per
    /// run. Wakes every `wait_for_history_ready` waiter and then hydrates
    /// the in-memory projection from the now-reachable archive — the same
    /// step `AppState::new()` used to perform synchronously before #116.
    /// Returns the hydration's shape (issue #139) so the caller can attach
    /// it to `startup.history_hydrate` instead of discarding it.
    pub fn set_history_ready(
        &self,
        store: Option<Arc<HistoryStore>>,
    ) -> crate::history_store::HydrationStats {
        if let Some(store) = &store {
            self.history_exclusions
                .lock()
                .unwrap()
                .bind(store.exclusion_path_identity());
        }
        let stats = match &store {
            Some(store) => {
                let _publication = self.history_publication.lock().unwrap();
                self.hydrate_history_from(store, true)
            }
            None => crate::history_store::HydrationStats::default(),
        };
        {
            let mut guard = self.history.lock().unwrap();
            *guard = match store {
                Some(store) => HistoryReadiness::Ready(store),
                None => HistoryReadiness::Unavailable,
            };
        }
        self.history_ready_cv.notify_all();
        stats
    }

    pub fn prepare_history_open(&self) {
        let _publication = self.history_publication.lock().unwrap();
        *self.history.lock().unwrap() = HistoryReadiness::Pending;
    }

    /// An unavailable run may have newer readable live content than the old
    /// archive. Keep those fallbacks until a fresh source scan reconciles them.
    pub fn attach_reopened_history(&self, store: Arc<HistoryStore>) {
        let _publication = self.history_publication.lock().unwrap();
        let live: Vec<Arc<Session>> = self
            .full_session_fallback
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        self.history_exclusions
            .lock()
            .unwrap()
            .bind(store.exclusion_path_identity());
        *self.history.lock().unwrap() = HistoryReadiness::Ready(store);
        self.history_ready_cv.notify_all();
        self.hydrate_history_inner(true);
        for session in live {
            if !self.may_publish_history(&session) {
                let key = session.effective_storage_id();
                self.sessions.remove(&key);
                self.full_session_fallback.remove(&key);
                self.ledger_stale.remove(&key);
                self.quota_points_index.remove_session(&key);
                continue;
            }
            let key = session.effective_storage_id();
            self.ledger_stale.insert(key.clone(), ());
            self.quota_points_index.update_session(&key, &session);
            self.sessions
                .insert(key, self.resident_from_live_parse(&session));
        }
        self.touch_sessions_generation();
    }

    /// Records the migration's most recently reported step, for
    /// `commands::get_history_status` to answer a listener that attaches
    /// after progress events already fired.
    pub fn record_history_step(&self, snapshot: HistoryStepSnapshot) {
        *self.last_history_step.lock().unwrap() = Some(snapshot);
    }

    pub fn last_history_step(&self) -> Option<HistoryStepSnapshot> {
        self.last_history_step.lock().unwrap().clone()
    }

    /// Records issue #162's history rebuild's most recently reported status,
    /// for `commands::get_history_rebuild_status`.
    pub fn set_history_rebuild_status(&self, snapshot: HistoryRebuildSnapshot) {
        *self.rebuild_status.lock().unwrap() = snapshot;
    }

    pub fn history_rebuild_status(&self) -> HistoryRebuildSnapshot {
        self.rebuild_status.lock().unwrap().clone()
    }

    pub fn current_scan_generation(&self) -> u64 {
        self.scan_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn advance_scan_generation(&self) -> u64 {
        self.scan_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    pub fn begin_instruction_scan(&self) -> u64 {
        // Starting a new generation must serialize with allowlist publication.
        // Otherwise an older scan could pass its generation check, lose the
        // race to this increment, and still replace the allowlist afterward.
        let _paths = self.instruction_paths.lock().unwrap();
        self.instruction_scan_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    pub fn cancel_instruction_scan(&self) -> u64 {
        // Cancellation and publication share the allowlist lock so a cancelled
        // generation cannot publish after this method returns.
        let _paths = self.instruction_paths.lock().unwrap();
        self.instruction_scan_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
    }

    pub fn cancel_instruction_scan_and_clear_paths(&self) -> u64 {
        let mut paths = self.instruction_paths.lock().unwrap();
        let cancelled = self
            .instruction_scan_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        paths.clear();
        cancelled
    }

    pub fn instruction_scan_is_current(&self, generation: u64) -> bool {
        self.instruction_scan_generation
            .load(std::sync::atomic::Ordering::Acquire)
            == generation
    }

    pub(crate) fn replace_session_watcher(&self, replacement: WatcherHandle) {
        let previous = {
            let mut installed = self.watcher.lock().unwrap();
            self.advance_scan_generation();
            self.clear_sessions();
            installed.replace(replacement)
        };
        drop(previous);
    }

    pub fn clear_sessions(&self) {
        self.session_paths.clear();
        self.transcript_observations.clear();
    }

    pub(crate) fn record_transcript_observation(
        &self,
        generation: u64,
        path: &Path,
        stamp: Option<String>,
    ) {
        if generation != self.current_scan_generation() {
            return;
        }
        let key = path_key(path);
        if let Some(stamp) = stamp {
            self.transcript_observations
                .insert(key, (generation, stamp));
        } else {
            self.transcript_observations.remove(&key);
        }
    }

    pub(crate) fn contains_session_path(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.session_paths.get(&key).is_some_and(|owner| {
            !owner.removed && owner.generation == self.current_scan_generation()
        })
    }

    pub(crate) fn transcript_observation(&self, session_id: &str, path: &Path) -> Option<String> {
        let key = path_key(path);
        let owner_generation = {
            let owner = self.session_paths.get(&key)?;
            if owner.storage_id != session_id
                || owner.removed
                || owner.generation != self.current_scan_generation()
            {
                return None;
            }
            owner.generation
        };
        let observation = self.transcript_observations.get(&key)?;
        (observation.0 == owner_generation).then(|| observation.1.clone())
    }

    /// Starts a durable location-observation generation for a bulk scan.
    /// The scan is still safe when the archive is unavailable: live session
    /// presentation continues, but no durability claim is made.
    pub fn begin_history_scan(&self) -> Option<i64> {
        let history = self.history_ready()?;
        match history.begin_scan() {
            Ok(generation) => {
                self.history_scan_generation
                    .store(generation, std::sync::atomic::Ordering::Release);
                Some(generation)
            }
            Err(error) => {
                tracing::warn!("could not begin durable history scan: {}", error);
                None
            }
        }
    }

    /// True when `storage_id`'s full content cannot be trusted to come back
    /// correctly from a fresh ledger read right now (issue #139): either the
    /// archive is not `Ready` at all, or this specific session's most recent
    /// durable persist attempt failed (`ledger_stale`). Distinct from
    /// [`Self::ledger_is_stale`], which also includes `rollup_deferred_stale`
    /// — a session whose *rollup* tables lag but whose row-level
    /// `session_json` (what [`HistoryStore::load_one`] reads) is perfectly
    /// current, so it needs no full-residency fallback at all.
    fn needs_full_residency(&self, storage_id: &str) -> bool {
        self.history_ready().is_none() || self.ledger_stale.contains_key(storage_id)
    }

    /// Builds the resident summary for a session whose content is freshly,
    /// authoritatively sourced from the ledger itself — a hydration load, a
    /// successful durable write's own round-tripped result, or a durable
    /// availability correction. These are always trustworthy regardless of
    /// this session's `ledger_stale`/`rollup_deferred_stale` marking (that
    /// marking is about *rollup* aggregation being behind, never about
    /// `session_json` itself), so this unconditionally clears any stale
    /// full-content fallback entry rather than consulting
    /// [`Self::needs_full_residency`].
    fn resident_from_ledger(&self, session: &Session) -> Arc<ResidentSession> {
        self.full_session_fallback
            .remove(&session.effective_storage_id());
        Arc::new(ResidentSession::of(session))
    }

    /// Builds the resident summary for a session that just came from a live
    /// parse (watcher append or bulk scan) and may or may not have been
    /// durably persisted successfully yet. When
    /// [`Self::needs_full_residency`] says the ledger cannot currently
    /// vouch for this session, the full content is kept in
    /// `full_session_fallback` alongside the summary so
    /// [`Self::full_session`]/[`Self::full_sessions`] and the
    /// `sessions_in_ranges` in-memory fallback keep working without it —
    /// otherwise any stale fallback entry is cleared, since a subsequent
    /// successful write means the ledger is trustworthy again.
    fn resident_from_live_parse(&self, session: &Session) -> Arc<ResidentSession> {
        let storage_id = session.effective_storage_id();
        if self.needs_full_residency(&storage_id) {
            self.full_session_fallback
                .insert(storage_id, Arc::new(session.clone()));
        } else {
            self.full_session_fallback.remove(&storage_id);
        }
        Arc::new(ResidentSession::of(session))
    }

    /// Only a path still owned by this exact storage identity can be read.
    pub(crate) fn registered_transcript_source(
        &self,
        session_id: &str,
    ) -> Option<crate::transcript::TranscriptSource> {
        let (path, source, parent_thread_id, id, harness) = {
            let resident = self.sessions.get(session_id)?;
            let summary = &resident.summary;
            (
                summary.file_path.clone(),
                summary.source.clone(),
                summary.parent_thread_id.clone(),
                summary.id.clone(),
                summary.harness.clone(),
            )
        };
        let owned = {
            let ownership = self.session_paths.get(&path_key(Path::new(&path)))?;
            ownership.storage_id == session_id
                && !ownership.removed
                && ownership.generation == self.current_scan_generation()
        };
        owned.then(|| {
            let identity = if source.as_deref() == Some("subagent") {
                parent_thread_id
                    .as_ref()
                    .map(|parent| crate::model::storage_id_for_claude_subagent(parent, &id))
                    .unwrap_or_else(|| crate::model::storage_id_for_session(&harness, &id))
            } else {
                crate::model::storage_id_for_session(&harness, &id)
            };
            crate::transcript::TranscriptSource {
                path,
                source_id: session_id.to_owned(),
                identity,
            }
        })
    }

    /// Resolves one session's full content (issue #139): from the resident
    /// full-content fallback if it is there, otherwise a fresh ledger read.
    /// `Ok(None)` means `session_id` is not a session this process knows
    /// about at all — the pre-#139 meaning of `get_session_details`
    /// returning nothing. Once a session *is* known, this never silently
    /// substitutes an empty/zero-usage `Session` for one it could not load
    /// (#116's honesty property) — a load failure is always `Err`.
    pub fn full_session(&self, session_id: &str) -> Result<Option<Session>, String> {
        if !self.sessions.contains_key(session_id) {
            let Some(history) = self.history_ready() else {
                return Ok(None);
            };
            if history
                .is_purged_key(session_id)
                .map_err(|error| error.to_string())?
            {
                return Err("this session's retained history was explicitly purged".into());
            }
            if !history
                .has_session_key(session_id)
                .map_err(|error| error.to_string())?
            {
                return Ok(None);
            }
        }
        Ok(self
            .full_sessions(std::slice::from_ref(&session_id.to_string()))?
            .pop()
            .map(|session| (*session).clone()))
    }

    /// Batched variant of [`Self::full_session`], for callers that need full
    /// content for many sessions at once (`sessions_in_ranges`'s in-memory
    /// fallback, `tool_impact`, `correlate_events`, `scan_git_outcomes`,
    /// token-budget quota evaluation). `ids` should already be filtered to
    /// keys the caller knows are current `sessions` entries — an id this
    /// process has never observed is simply not resolvable and is not
    /// treated as an error here (mirrors this method's pre-#139 callers,
    /// which already silently skipped an id absent from `state.sessions`).
    /// What *is* an error: an id that is known but cannot be resolved —
    /// the ledger is not ready, or a load failed — rather than silently
    /// returning fewer sessions than requested and letting an aggregate look
    /// complete when it is not (#116).
    pub fn full_sessions(&self, ids: &[String]) -> Result<Vec<Arc<Session>>, String> {
        let mut out = Vec::with_capacity(ids.len());
        let mut to_load: Vec<String> = Vec::new();
        for id in ids {
            match self.full_session_fallback.get(id) {
                Some(full) => out.push(full.value().clone()),
                None => to_load.push(id.clone()),
            }
        }
        if !to_load.is_empty() {
            let history = self.history_ready().ok_or_else(|| {
                "durable history is not available; full session content cannot be loaded"
                    .to_string()
            })?;
            let loaded = history
                .load_many(&to_load)
                .map_err(|error| format!("could not load session content: {error}"))?;
            if loaded.len() != to_load.len() {
                return Err(format!(
                    "could not load {} of {} requested session(s) from durable history",
                    to_load.len() - loaded.len(),
                    to_load.len()
                ));
            }
            out.extend(loaded.into_iter().map(|stored| Arc::new(stored.session)));
        }
        Ok(out)
    }

    /// Reconciles a freshly parsed source with the durable archive before it
    /// can enter the in-memory projection. This is what makes a moved file
    /// retain its identity and lets duplicate provider IDs be disambiguated.
    pub fn reconcile_observed_session(&self, path: &Path, session: Session) -> ReconciledSession {
        let _publication = self.history_publication.lock().unwrap();
        let generation = self
            .history_scan_generation
            .load(std::sync::atomic::Ordering::Acquire);
        self.reconcile_session_at_generation(path, session, generation, false)
    }

    /// Variant for bulk scans. The generation belongs to that scan rather
    /// than the mutable live watcher generation, so a superseded scan cannot
    /// accidentally stamp locations as seen by a newer one.
    pub fn reconcile_scanned_session_if_current(
        &self,
        app_generation: u64,
        path: &Path,
        session: Session,
        history_generation: Option<i64>,
    ) -> Option<ReconciledSession> {
        // This closes the otherwise subtle race between an app scan
        // generation check and the durable write: set_config holds the same
        // transition mutex while invalidating a scan generation.
        let _transition = self.config_transition.lock().unwrap();
        if self.current_scan_generation() != app_generation {
            return None;
        }

        // Hold this path's DashMap entry through the durable write. A remove
        // either happened first (and its tombstone rejects this callback), or
        // waits until observe has completed and then marks the location
        // missing. That prevents a late scan result from resurrecting a
        // removed source in either the archive or the live projection.
        let key = path_key(path);
        let path_state = self
            .session_paths
            .entry(key)
            .or_insert_with(|| PathSessionState {
                generation: app_generation,
                storage_id: String::new(),
                watcher_touched: false,
                removed: false,
            });
        if path_state.generation == app_generation
            && (path_state.watcher_touched || path_state.removed)
        {
            return None;
        }
        let reconciled = self.reconcile_session_at_generation(
            path,
            session,
            history_generation.unwrap_or(0),
            true,
        );
        drop(path_state);
        Some(reconciled)
    }

    /// `bulk` selects [`HistoryStore::observe_bulk`] (deferred rollup
    /// maintenance, issue #132) over [`HistoryStore::observe_with_displaced`]
    /// (immediate per-session rollup maintenance). Only
    /// `reconcile_scanned_session_if_current` — the bulk-scan path — passes
    /// `true`; the live watcher path (`reconcile_observed_session`) touches
    /// at most one session at a time, where per-session rollup maintenance
    /// was never the cost problem.
    fn reconcile_session_at_generation(
        &self,
        path: &Path,
        mut session: Session,
        generation: i64,
        bulk: bool,
    ) -> ReconciledSession {
        let Some(history) = self.history_ready() else {
            return ReconciledSession {
                session,
                displaced: None,
            };
        };
        if bulk {
            match history.observe_bulk(path, &session, generation) {
                Ok(outcome) => self.apply_bulk_outcome(outcome),
                Err(error) => {
                    if error.is::<crate::history_store::PurgedSource>() {
                        session.lifecycle = crate::model::SessionLifecycle::Purged;
                        return ReconciledSession {
                            session,
                            displaced: None,
                        };
                    }
                    tracing::warn!(
                        "could not persist session history for {:?}: {}",
                        path,
                        error
                    );
                    self.ledger_stale.insert(session.effective_storage_id(), ());
                    ReconciledSession {
                        session,
                        displaced: None,
                    }
                }
            }
        } else {
            match history.observe_with_displaced(path, &session, generation) {
                Ok((stored, displaced)) => {
                    self.ledger_stale.remove(&stored.key);
                    // A non-bulk observe always maintains rollups
                    // immediately, so this session's rollups are correct
                    // regardless of any earlier bulk scan that had not yet
                    // rebuilt them.
                    self.rollup_deferred_stale.remove(&stored.key);
                    let displaced = displaced.map(|stored| {
                        self.quota_points_index
                            .update_session(&stored.key, &stored.session);
                        self.sessions
                            .insert(stored.key, self.resident_from_ledger(&stored.session));
                        self.touch_sessions_generation();
                        stored.session
                    });
                    ReconciledSession {
                        session: stored.session,
                        displaced,
                    }
                }
                Err(error) => {
                    if error.is::<crate::history_store::PurgedSource>() {
                        session.lifecycle = crate::model::SessionLifecycle::Purged;
                        return ReconciledSession {
                            session,
                            displaced: None,
                        };
                    }
                    tracing::warn!(
                        "could not persist session history for {:?}: {}",
                        path,
                        error
                    );
                    self.ledger_stale.insert(session.effective_storage_id(), ());
                    ReconciledSession {
                        session,
                        displaced: None,
                    }
                }
            }
        }
    }

    /// Shared tail of a successful [`HistoryStore::observe_bulk`]/
    /// [`HistoryStore::observe_bulk_batch`] item: updates the two staleness
    /// sets and publishes a displaced session exactly as the single-item
    /// bulk branch of [`Self::reconcile_session_at_generation`] always has.
    fn apply_bulk_outcome(
        &self,
        outcome: crate::history_store::BulkObserveOutcome,
    ) -> ReconciledSession {
        self.ledger_stale.remove(&outcome.stored.key);
        if outcome.rollups_deferred {
            self.rollup_deferred_stale
                .insert(outcome.stored.key.clone(), ());
        } else {
            self.rollup_deferred_stale.remove(&outcome.stored.key);
        }
        let displaced = outcome.displaced.map(|stored| {
            self.quota_points_index
                .update_session(&stored.key, &stored.session);
            self.sessions
                .insert(stored.key, self.resident_from_ledger(&stored.session));
            self.touch_sessions_generation();
            stored.session
        });
        ReconciledSession {
            session: outcome.stored.session,
            displaced,
        }
    }

    /// Publishes one session's content after issue #162's history rebuild
    /// durably rewrote it via `HistoryStore::observe_bulk`/
    /// `observe_bulk_batch`. Applies the same in-memory bookkeeping
    /// [`Self::apply_bulk_outcome`] and [`Self::publish_scanned_session`]
    /// together perform for a normal bulk scan's write —
    /// `ledger_stale`/`rollup_deferred_stale` cleared or set from
    /// `outcome.rollups_deferred`, `quota_points_index` updated, the
    /// resident summary replaced, `sessions_generation` bumped — but skips
    /// `publish_scanned_session`'s `session_paths`/`current_scan_generation`
    /// arbitration entirely: a rebuild only ever revisits a source path this
    /// process's ledger already tracks (it never discovers a new one), so
    /// there is no "did a scan or watcher already claim this path" race to
    /// resolve the way fresh discovery has to.
    pub fn publish_rebuilt_session(&self, outcome: crate::history_store::BulkObserveOutcome) {
        let _publication = self.history_publication.lock().unwrap();
        if !self.may_publish_history(&outcome.stored.session) {
            return;
        }
        self.ledger_stale.remove(&outcome.stored.key);
        if outcome.rollups_deferred {
            self.rollup_deferred_stale
                .insert(outcome.stored.key.clone(), ());
        } else {
            self.rollup_deferred_stale.remove(&outcome.stored.key);
        }
        self.quota_points_index
            .update_session(&outcome.stored.key, &outcome.stored.session);
        self.sessions.insert(
            outcome.stored.key.clone(),
            self.resident_from_ledger(&outcome.stored.session),
        );
        if let Some(displaced) = outcome.displaced {
            self.quota_points_index
                .update_session(&displaced.key, &displaced.session);
            self.sessions
                .insert(displaced.key, self.resident_from_ledger(&displaced.session));
        }
        self.touch_sessions_generation();
    }

    /// Batched variant of [`Self::reconcile_scanned_session_if_current`]
    /// (issue #132): every item in `items` shares one durable-write
    /// transaction ([`HistoryStore::observe_bulk_batch`]) instead of one
    /// transaction each — the actual fix for the scan-write serialization
    /// this issue names. `scanner::scan_all` is this method's only caller
    /// path (via `commands::spawn_scan`'s batch closure), handing it one
    /// [`crate::scanner::SCAN_WRITE_BATCH_SIZE`]-sized chunk at a time.
    ///
    /// Each item's `session_paths` eligibility (a same-generation watcher
    /// touch or removal tombstone must win) is still checked and reserved
    /// per item, exactly like the single-item path — but only for the
    /// duration of that check, not held across the shared durable write the
    /// way the single-item path holds its one entry across its one write.
    /// Holding many `session_paths` entries open at once around one shared
    /// transaction risks a same-shard DashMap write-lock re-entry — a real
    /// deadlock, not merely a slower path — the moment two of this batch's
    /// distinct paths happen to hash into the same internal shard, which at
    /// a batch size in the tens is the expected case, not an edge case.
    ///
    /// Releasing the reservation before the write opens a window: a
    /// watcher-driven removal for one of this batch's paths can land
    /// between this reservation and the batch's commit, and the batch's
    /// write can durably mark that path `present` after the removal already
    /// marked it `missing`. Unlike an in-place session-content race (which
    /// `history_store::store_snapshot`'s monotonicity check already resolves regardless
    /// of commit order — a stale write to `session_snapshots` simply loses,
    /// whichever transaction commits last), there is no such ordering-
    /// independent guard on `source_locations.present`; a plain last-write-
    /// wins column needs an explicit correction pass instead. That pass is
    /// [`Self::reconcile_removals_racing_batch_commit`], run unconditionally
    /// after the durable write below (batched or, on failure, the per-item
    /// fallback) for every path this call touched: it re-checks
    /// `session_paths` for a same-generation removal and, if one raced,
    /// durably corrects it via the same [`HistoryStore::mark_path_missing`]
    /// a live removal would have taken and republishes the corrected
    /// `Missing` session into `state.sessions` immediately — restoring the
    /// single-item path's guarantee ("a late scan result cannot resurrect a
    /// removed source in either the archive or the live projection")
    /// without holding any lock across the write, and converging
    /// immediately rather than only self-healing at the next full scan. The
    /// single-item watcher-append path (`reconcile_observed_session`) does
    /// not go through this method at all and keeps its existing, stronger
    /// guarantee (it never needed this correction pass to begin with).
    ///
    /// On a durable-write failure for the whole batch (`observe_bulk_batch`
    /// rolls the whole shared transaction back on any single item's error —
    /// see its own doc comment), falls back to writing this batch one
    /// session at a time via the single-item bulk path, preserving today's
    /// per-session failure isolation rather than losing an entire batch to
    /// one malformed session.
    pub fn reconcile_scanned_batch_if_current(
        &self,
        app_generation: u64,
        history_generation: Option<i64>,
        items: Vec<(std::path::PathBuf, Session)>,
    ) -> Vec<(std::path::PathBuf, ReconciledSession)> {
        // Mirrors the single-item path: holding this for the whole call
        // closes the same race with `set_config`'s generation bump.
        //
        // Instrumented (issue #182): this is the lock a bulk scan's writers
        // contend on, and whether that queue is what sets the startup memory
        // peak cannot be decided without measuring it. The measurement is
        // three relaxed atomics and two `Instant`s on a path that is about
        // to take a mutex and open a transaction, so it cannot plausibly
        // perturb what it measures.
        let waiters = self
            .scan_write_lock
            .waiting_now
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        self.scan_write_lock
            .max_waiters
            .fetch_max(waiters, Ordering::Relaxed);
        let wait_started = std::time::Instant::now();
        let _transition = self.config_transition.lock().unwrap();
        let waited = wait_started.elapsed();
        self.scan_write_lock
            .waiting_now
            .fetch_sub(1, Ordering::Relaxed);
        self.scan_write_lock
            .acquisitions
            .fetch_add(1, Ordering::Relaxed);
        let waited_us = waited.as_micros() as u64;
        self.scan_write_lock
            .wait_total_us
            .fetch_add(waited_us, Ordering::Relaxed);
        self.scan_write_lock
            .wait_max_us
            .fetch_max(waited_us, Ordering::Relaxed);
        let held_started = std::time::Instant::now();
        let heap_on_entry =
            crate::memory::heap_tracking_enabled().then(crate::memory::heap_allocated_bytes_raw);
        // Records the held duration and in-lock heap growth however this
        // function returns — including the superseded-generation early
        // return immediately below, which is itself a lock acquisition worth
        // counting.
        let _held = ScanWriteLockHold {
            stats: &self.scan_write_lock,
            started: held_started,
            heap_on_entry,
        };
        if self.current_scan_generation() != app_generation {
            return Vec::new();
        }

        let mut eligible: Vec<(std::path::PathBuf, Session)> = Vec::with_capacity(items.len());
        for (path, session) in items {
            let key = path_key(&path);
            let path_state = self
                .session_paths
                .entry(key)
                .or_insert_with(|| PathSessionState {
                    generation: app_generation,
                    storage_id: String::new(),
                    watcher_touched: false,
                    removed: false,
                });
            let ineligible = path_state.generation == app_generation
                && (path_state.watcher_touched || path_state.removed);
            drop(path_state);
            if !ineligible {
                eligible.push((path, session));
            }
        }
        if eligible.is_empty() {
            return Vec::new();
        }

        let Some(history) = self.history_ready() else {
            return eligible
                .into_iter()
                .map(|(path, session)| {
                    (
                        path,
                        ReconciledSession {
                            session,
                            displaced: None,
                        },
                    )
                })
                .collect();
        };

        let generation = history_generation.unwrap_or(0);
        let paths: Vec<std::path::PathBuf> = eligible
            .iter()
            .map(|(path, _session)| path.clone())
            .collect();
        let batch: Vec<(&Path, &Session, i64)> = eligible
            .iter()
            .map(|(path, session)| (path.as_path(), session, generation))
            .collect();

        let reconciled = match history.observe_bulk_batch(&batch) {
            Ok(outcomes) => eligible
                .into_iter()
                .zip(outcomes)
                .map(|((path, _session), outcome)| (path, self.apply_bulk_outcome(outcome)))
                .collect(),
            Err(error) => {
                tracing::warn!(
                    "could not persist session history batch of {} session(s) as one \
                     transaction, retrying one at a time: {}",
                    eligible.len(),
                    error
                );
                eligible
                    .into_iter()
                    .map(|(path, session)| {
                        let reconciled =
                            self.reconcile_session_at_generation(&path, session, generation, true);
                        (path, reconciled)
                    })
                    .collect()
            }
        };
        // Runs regardless of which branch above wrote the durable rows:
        // both drop `session_paths` reservations before their write, so
        // both are exposed to the same removal-race window.
        self.reconcile_removals_racing_batch_commit(app_generation, &history, &paths);
        reconciled
    }

    /// Post-commit half of the removal-race correction
    /// [`Self::reconcile_scanned_batch_if_current`] documents on itself: for
    /// every path that call just durably wrote, re-checks `session_paths`
    /// for a same-generation removal tombstone. `mark_source_missing` always
    /// sets `removed` and `watcher_touched` together for a real removal, so
    /// checking `removed` alone is precise — nothing else in this module
    /// sets it. A hit means a watcher-driven removal landed in the window
    /// between this path's eligibility reservation and the batch's commit;
    /// this durably corrects it via the exact `HistoryStore::mark_path_missing`
    /// call a live removal takes, and republishes the corrected `Missing`
    /// session into `state.sessions` so the live projection converges
    /// immediately too, not just the archive.
    ///
    /// Idempotent and safe regardless of ordering against a concurrent
    /// `mark_source_missing`'s own durable write: both agree on
    /// `present = 0`, so whichever actually commits last does not matter,
    /// and calling `mark_path_missing` again when it already ran is a
    /// harmless no-op update. A path with no removal (the overwhelmingly
    /// common case) costs one DashMap lookup and nothing else.
    fn reconcile_removals_racing_batch_commit(
        &self,
        app_generation: u64,
        history: &crate::history_store::HistoryStore,
        paths: &[std::path::PathBuf],
    ) {
        for path in paths {
            let key = path_key(path);
            let raced = self
                .session_paths
                .get(&key)
                .is_some_and(|state| state.generation == app_generation && state.removed);
            if !raced {
                continue;
            }
            match history.mark_path_missing(path) {
                Ok(Some(stored)) => {
                    tracing::debug!(
                        "corrected a durable resurrection for {:?}: a watcher removal raced \
                         its batch write",
                        path
                    );
                    self.quota_points_index
                        .update_session(&stored.key, &stored.session);
                    self.sessions
                        .insert(stored.key, self.resident_from_ledger(&stored.session));
                    self.touch_sessions_generation();
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        "could not correct durable source availability for {:?} after a \
                         removal raced its batch write: {}",
                        path,
                        error
                    );
                }
            }
        }
    }

    /// True when this session's ledger rows cannot be trusted for rollup-
    /// backed aggregation: either its latest persist failed (`ledger_stale`),
    /// or a bulk scan durably wrote its facts but has not yet rebuilt
    /// `rollup_*` for it (`rollup_deferred_stale`, issue #132). Either way
    /// the caller (`commands::sessions_in_ranges`) must compute this session
    /// from in-memory history instead of the ledger's rollup fast path.
    pub fn ledger_is_stale(&self, storage_id: &str) -> bool {
        self.ledger_stale.contains_key(storage_id)
            || self.rollup_deferred_stale.contains_key(storage_id)
    }

    /// Runs `HistoryStore::rebuild_rollups_if_stale` and, if it actually
    /// rebuilt, clears every session this process had marked
    /// `rollup_deferred_stale` — a full rebuild is global, so it resolves
    /// every session's deferred rollup regardless of which bulk-scan
    /// generation deferred it. The only caller is `commands::spawn_scan`,
    /// once per completed (non-superseded) scan, unconditionally — whether
    /// or not the scan reported parse failures, since a deferred rollup is
    /// orthogonal to whether source availability could be finalized.
    /// Returns what the rebuild actually did, for the caller's metric (issue
    /// #140/#154): "nothing was deferred", "rebuilt the deferred sessions",
    /// and "rebuilt everything" all take this path, and only a recording can
    /// otherwise tell them apart.
    ///
    /// Clearing every in-memory `rollup_deferred_stale` marker stays correct
    /// now that the rebuild is scoped (issue #154). Every session this
    /// process deferred recorded a durable pending row at the same time, and
    /// those rows are only ever deleted by a rebuild — so the scoped rebuild
    /// covers at least this process's deferred set, and possibly more (rows
    /// left by a previous run that died mid-scan).
    pub fn finalize_bulk_scan_rollups(&self) -> RollupRebuildOutcome {
        let Some(history) = self.history_ready() else {
            return RollupRebuildOutcome::NothingDeferred;
        };
        match history.rebuild_rollups_if_stale_reporting_scope() {
            Ok(RollupRebuildOutcome::NothingDeferred) => RollupRebuildOutcome::NothingDeferred,
            Ok(outcome) => {
                self.rollup_deferred_stale.clear();
                outcome
            }
            Err(error) => {
                tracing::warn!(
                    "could not rebuild durable history rollups after scan: {}",
                    error
                );
                RollupRebuildOutcome::NothingDeferred
            }
        }
    }

    /// Completes an error-free current scan: marks locations `finish_scan`
    /// found unseen as missing, then refreshes only the in-memory sessions
    /// that transition affected (issue #132/#139/#140).
    ///
    /// This used to call the same wholesale [`Self::hydrate_history`] the
    /// true startup path uses — re-deserializing every archived session's
    /// snapshot just to notice the handful `finish_scan`'s `UPDATE` actually
    /// touched. On the corpus a v0.8.8 field recording measured, that made
    /// this call's cost comparable to `startup.history_hydrate`'s ~33s, and
    /// it ran on *every* bulk scan, not just at startup — yet it had no
    /// metric of its own, so it was invisible inside `startup.bulk_scan`'s
    /// unaccounted residual (issue #140). `HistoryStore::finish_scan` now
    /// reports exactly which session keys it changed, and each is reloaded
    /// with [`HistoryStore::load_one`] — the same per-session query
    /// `Self::apply_loaded_session`'s other caller (`Self::hydrate_history`)
    /// already used — instead of the whole corpus.
    pub fn finish_history_scan(&self, generation: i64) -> Vec<Session> {
        let Some(history) = self.history_ready() else {
            return Vec::new();
        };
        let affected_keys = match history.finish_scan(generation) {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!("could not finish durable history scan: {}", error);
                return Vec::new();
            }
        };
        let mut changed = Vec::with_capacity(affected_keys.len());
        for key in &affected_keys {
            match history.load_one(key) {
                Ok(stored) => {
                    if let Some(session) = self.apply_loaded_session(stored) {
                        changed.push(session);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        "could not reload session {} after finishing scan: {}",
                        key,
                        error
                    );
                }
            }
        }
        changed
    }

    /// Applies one freshly loaded archived session to the in-memory
    /// projection, exactly like a single iteration of [`Self::hydrate_history`]'s
    /// loop. Shared with [`Self::finish_history_scan`] so both call sites
    /// publish and detect changes identically regardless of whether they
    /// loaded the whole corpus or one session.
    fn apply_loaded_session(&self, stored: crate::history_store::StoredSession) -> Option<Session> {
        let _publication = self.history_publication.lock().unwrap();
        self.apply_loaded_session_inner(stored)
    }

    fn apply_loaded_session_inner(
        &self,
        stored: crate::history_store::StoredSession,
    ) -> Option<Session> {
        if !self.may_publish_history(&stored.session) {
            return None;
        }
        let session = stored.session;
        let key = stored.key;
        // Scan callbacks already emit fresh present snapshots. Here we only
        // need to announce availability/path transitions caused by archive
        // reconciliation (most notably a missing source).
        let is_changed = self.sessions.get(&key).is_none_or(|existing| {
            existing.summary.source_availability != session.source_availability
                || existing.summary.lifecycle != session.lifecycle
                || existing.summary.file_path != session.file_path
        });
        self.quota_points_index.update_session(&key, &session);
        self.sessions
            .insert(key, self.resident_from_ledger(&session));
        self.touch_sessions_generation();
        is_changed.then_some(session)
    }

    /// Loads every archived session into the in-memory projection. The store
    /// is authoritative for availability; this is the true startup hydration
    /// path — [`Self::finish_history_scan`] deliberately does not call this
    /// anymore; see its doc comment.
    ///
    /// Streams via [`HistoryStore::stream_sessions`] rather than collecting
    /// a `Vec<StoredSession>` first (field regression on #139: what stayed
    /// *resident* after hydration shrank, but what got *allocated* during it
    /// did not — the old `Vec<StoredSession>` still peaked at the whole
    /// corpus's full content, deserialized, live at once, before this loop
    /// could drop any of it one at a time). Each `StoredSession` is applied
    /// and dropped before the next one is even read off the connection, so
    /// peak allocation here is O(one session) rather than O(corpus); this is
    /// still a streaming change, not a semantic one — `state.sessions` and
    /// `ledger_stale` end up populated exactly as before.
    pub fn hydrate_history(&self) -> crate::history_store::HydrationStats {
        // Match watcher/reopen lock order: publication precedes the ledger
        // writer. Keep the streamed snapshot and its publication together so
        // an older hydration row cannot replace a newer update or removal.
        let _publication = self.history_publication.lock().unwrap();
        self.hydrate_history_inner(true)
    }

    fn hydrate_history_inner(
        &self,
        publication_held: bool,
    ) -> crate::history_store::HydrationStats {
        let Some(history) = self.history_ready() else {
            return crate::history_store::HydrationStats::default();
        };
        self.hydrate_history_from(&history, publication_held)
    }

    fn hydrate_history_from(
        &self,
        history: &HistoryStore,
        publication_held: bool,
    ) -> crate::history_store::HydrationStats {
        // Dirty markings survive restarts in the store itself; rebuild the
        // in-process stale set so ledger-backed aggregation keeps routing
        // these sessions through in-memory history. Populated before the
        // session stream below, same relative order as when this collected
        // a `Vec` first and applied it afterward.
        match history.dirty_session_keys() {
            Ok(keys) => {
                for key in keys {
                    self.ledger_stale.insert(key, ());
                }
            }
            Err(error) => {
                tracing::warn!("could not load ledger-dirty markings: {}", error);
            }
        }
        match history.stream_sessions(|stored| {
            if publication_held {
                self.apply_loaded_session_inner(stored);
            } else {
                self.apply_loaded_session(stored);
            }
        }) {
            Ok(stats) => stats,
            Err(error) => {
                tracing::warn!("could not load durable session history: {}", error);
                crate::history_store::HydrationStats::default()
            }
        }
    }

    /// Persists an in-memory overlay driven by a metadata-level change (a
    /// caller-supplied full `Session`) without changing source ownership.
    ///
    /// The write itself is not metadata-only: [`HistoryStore::update_snapshot`]
    /// serializes the whole session, message text included. See its doc
    /// comment for why that distinction is worth stating (issue #38).
    ///
    /// General-purpose: unlike
    /// [`Self::persist_thread_name_overlay_batch`], this accepts arbitrary
    /// caller-side content and so still needs [`HistoryStore::update_snapshot`]'s
    /// divergence detection against the ledger's own facts. The session-index
    /// thread-name overlay — this method's original and, as of the field
    /// regression on issues #139/#141, only in-tree caller — has moved to
    /// `persist_thread_name_overlay_batch` instead, since it only ever
    /// changes one field and never needs full session content at all. Kept
    /// as the general primitive for a future overlay that does need to
    /// write arbitrary caller-supplied content.
    pub fn persist_session_metadata(&self, session: &Session) {
        let Some(history) = self.history_ready() else {
            return;
        };
        if let Err(error) = history.update_snapshot(session) {
            tracing::warn!(
                "could not persist session snapshot for {}: {}",
                session.effective_storage_id(),
                error
            );
        }
    }

    /// Batched variant of [`Self::persist_session_metadata`] (issue #141):
    /// every session in `sessions` shares one durable-write transaction
    /// ([`HistoryStore::update_snapshot_batch`]) instead of one transaction
    /// per session — the same shape [`Self::reconcile_scanned_batch_if_current`]
    /// uses for the scan's own write path. On a whole-batch failure, falls
    /// back to writing each session individually via
    /// [`Self::persist_session_metadata`], preserving today's per-session
    /// failure isolation rather than silently dropping the rest of the
    /// batch's metadata updates. See `persist_session_metadata`'s doc
    /// comment: also general-purpose, also with no in-tree caller as of the
    /// #139/#141 field regression's fix, for the same reason.
    pub fn persist_session_metadata_batch(&self, sessions: &[Session]) {
        if sessions.is_empty() {
            return;
        }
        let Some(history) = self.history_ready() else {
            return;
        };
        if let Err(error) = history.update_snapshot_batch(sessions) {
            tracing::warn!(
                "could not persist session snapshot batch of {} session(s) as \
                 one transaction, retrying one at a time: {}",
                sessions.len(),
                error
            );
            for session in sessions {
                self.persist_session_metadata(session);
            }
        }
    }

    /// Targeted metadata-only durable write for the session-index overlay
    /// (issue #141 field regression): `updates` is `(storage key, new
    /// thread_name)` pairs read straight off the just-patched
    /// `ResidentSession` summaries. Unlike [`Self::persist_session_metadata_batch`],
    /// this never needs this pass's full session content — no
    /// `AppState::full_sessions` ledger read of turns/token histories/tool
    /// observations happens on this path at all; see
    /// [`crate::history_store::HistoryStore::overlay_thread_names`]'s doc
    /// comment for the investigation behind that. Falls back to one-at-a-
    /// time retries on a whole-batch failure, mirroring
    /// `persist_session_metadata_batch`.
    pub fn persist_thread_name_overlay_batch(&self, updates: &[(String, Option<String>)]) {
        if updates.is_empty() {
            return;
        }
        let Some(history) = self.history_ready() else {
            return;
        };
        if let Err(error) = history.overlay_thread_names(updates) {
            tracing::warn!(
                "could not persist thread-name overlay batch of {} session(s) as one \
                 transaction, retrying one at a time: {}",
                updates.len(),
                error
            );
            for update in updates {
                if let Err(error) = history.overlay_thread_names(std::slice::from_ref(update)) {
                    tracing::warn!(
                        "could not persist thread-name overlay for {}: {}",
                        update.0,
                        error
                    );
                }
            }
        }
    }

    /// Converts a physical source deletion into a retained, availability-
    /// marked session. It never removes the logical session from memory.
    /// Returns the resident summary (issue #139) rather than a full
    /// `Session` — every caller only ever needed it to build the
    /// `session-updated` event payload, which is summary-shaped already.
    pub fn mark_source_missing(&self, path: &Path) -> Option<SessionSummary> {
        let _publication = self.history_publication.lock().unwrap();
        // Write the tombstone before touching SQLite. A bulk worker that has
        // already parsed this path must see it before it can observe/publish
        // stale Present state.
        let key = path_key(path);
        let storage_id = self
            .session_paths
            .get(&key)
            .map(|state| state.storage_id.clone());
        let generation = self.current_scan_generation();
        self.session_paths
            .entry(key.clone())
            .and_modify(|state| {
                state.generation = generation;
                state.watcher_touched = true;
                state.removed = true;
            })
            .or_insert_with(|| PathSessionState {
                generation,
                storage_id: storage_id.clone().unwrap_or_default(),
                watcher_touched: true,
                removed: true,
            });
        let persisted =
            self.history_ready()
                .and_then(|history| match history.mark_path_missing(path) {
                    Ok(stored) => stored,
                    Err(error) => {
                        tracing::warn!(
                            "could not mark durable source missing for {:?}: {}",
                            path,
                            error
                        );
                        None
                    }
                });
        let durable_storage_id = persisted.as_ref().map(|stored| stored.key.clone());
        if let Some(durable_storage_id) = durable_storage_id {
            if let Some(mut state) = self.session_paths.get_mut(&key) {
                state.storage_id = durable_storage_id;
            }
        }
        if let Some(stored) = persisted {
            self.quota_points_index
                .update_session(&stored.key, &stored.session);
            let summary = SessionSummary::of(&stored.session);
            self.sessions
                .insert(stored.key, self.resident_from_ledger(&stored.session));
            self.touch_sessions_generation();
            return Some(summary);
        }
        let storage_id = storage_id?;
        let still_present_elsewhere = self
            .session_paths
            .iter()
            .any(|entry| entry.storage_id == storage_id && !entry.removed);
        if still_present_elsewhere {
            return self
                .sessions
                .get(&storage_id)
                .map(|resident| resident.summary.clone());
        }
        let mut resident = self.sessions.get_mut(&storage_id)?;
        let resident = std::sync::Arc::make_mut(resident.value_mut());
        resident.summary.source_availability = SourceAvailability::Missing;
        resident.summary.lifecycle = crate::model::SessionLifecycle::Retained;
        // A companion full-content fallback entry (kept only when the
        // ledger could not vouch for this session) must stay consistent
        // too, since `Self::full_session`/`full_sessions` hand its
        // `source_availability` straight to callers.
        if let Some(mut full) = self.full_session_fallback.get_mut(&storage_id) {
            let full = std::sync::Arc::make_mut(&mut full);
            full.source_availability = SourceAvailability::Missing;
            full.lifecycle = crate::model::SessionLifecycle::Retained;
        }
        // Deliberately does not call `quota_points_index.update_session`
        // here: the only field this branch changes is
        // `source_availability`, which `QuotaPointsIndex` never reads (it
        // only folds in `rate_limits_history`/`credits_*`/`harness`/
        // `last_event_at`, none of which moved), so retracting and
        // re-adding this session's points would be a same-result, wasted
        // O(points) pass rather than a correctness requirement — and doing
        // it would need a full `Session` this branch no longer has on hand.
        self.touch_sessions_generation();
        Some(resident.summary.clone())
    }

    pub fn publish_instruction_paths_if_current(
        &self,
        generation: u64,
        paths: impl IntoIterator<Item = String>,
    ) -> bool {
        let mut allowed = self.instruction_paths.lock().unwrap();
        if !self.instruction_scan_is_current(generation) {
            return false;
        }
        *allowed = paths.into_iter().collect();
        true
    }

    pub fn instruction_path_allowed(&self, path: &Path) -> bool {
        self.instruction_paths
            .lock()
            .unwrap()
            .contains(&path_key(path))
    }

    /// Publishes a bulk-scan result unless the live watcher already observed
    /// this path in the same generation. The path entry serializes scan and
    /// watcher publication so an older scan cannot win a last-write race.
    pub fn publish_scanned_session(&self, generation: u64, path: &Path, session: Session) -> bool {
        let _publication = self.history_publication.lock().unwrap();
        if !self.may_publish_history(&session) {
            return false;
        }
        if self.current_scan_generation() != generation {
            return false;
        }
        let key = path_key(path);
        let storage_id = session.effective_storage_id();
        let mut path_state = self
            .session_paths
            .entry(key)
            .or_insert_with(|| PathSessionState {
                generation,
                storage_id: storage_id.clone(),
                watcher_touched: false,
                removed: false,
            });
        if self.current_scan_generation() != generation {
            return false;
        }
        if path_state.generation == generation && (path_state.watcher_touched || path_state.removed)
        {
            return false;
        }
        let replaced = (path_state.generation == generation)
            .then(|| path_state.storage_id.clone())
            .filter(|previous| previous != &storage_id);
        *path_state = PathSessionState {
            generation,
            storage_id: storage_id.clone(),
            watcher_touched: false,
            removed: false,
        };
        drop(path_state);
        self.attention.observe(&session, Utc::now(), false);
        self.quota_points_index
            .update_session(&storage_id, &session);
        self.sessions
            .insert(storage_id, self.resident_from_live_parse(&session));
        self.touch_sessions_generation();
        let _ = replaced;
        true
    }

    pub fn publish_watched_session(&self, path: &Path, session: Session) -> bool {
        let _publication = self.history_publication.lock().unwrap();
        if !self.may_publish_history(&session) {
            return false;
        }
        let generation = self.current_scan_generation();
        let key = path_key(path);
        let storage_id = session.effective_storage_id();
        let mut path_state = self
            .session_paths
            .entry(key)
            .or_insert_with(|| PathSessionState {
                generation,
                storage_id: storage_id.clone(),
                watcher_touched: true,
                removed: false,
            });
        let replaced = (path_state.generation == generation)
            .then(|| path_state.storage_id.clone())
            .filter(|previous| previous != &storage_id);
        *path_state = PathSessionState {
            generation,
            storage_id: storage_id.clone(),
            watcher_touched: true,
            removed: false,
        };
        drop(path_state);
        self.attention.observe(&session, Utc::now(), true);
        self.quota_points_index
            .update_session(&storage_id, &session);
        self.sessions
            .insert(storage_id, self.resident_from_live_parse(&session));
        self.touch_sessions_generation();
        let _ = replaced;
        true
    }

    fn may_publish_history(&self, session: &Session) -> bool {
        if session.lifecycle == crate::model::SessionLifecycle::Purged {
            return false;
        }
        let Ok(independent_excluded) = self.history_exclusions.lock().unwrap().is_excluded(session)
        else {
            return false;
        };
        match self.history_ready() {
            Some(history) => history
                .is_session_excluded(session)
                .map_or(!independent_excluded, |excluded| !excluded),
            None => !independent_excluded,
        }
    }

    pub fn session_summaries(&self) -> Result<Vec<SessionSummary>, String> {
        if matches!(self.history_readiness(), HistoryReadinessKind::Pending) {
            return Err("durable history is still preparing; retry shortly".into());
        }
        let _publication = self.history_publication.lock().unwrap();
        let mut summaries: HashMap<String, SessionSummary> = match self.history_ready() {
            Some(history) => match history.session_summaries() {
                Ok(rows) => rows
                    .into_iter()
                    .map(|summary| (summary.storage_id.clone(), summary))
                    .collect(),
                Err(error) => {
                    *self.history_failure.lock().unwrap() =
                        Some(crate::history_store::HistoryFailure::from_error(&error));
                    // Preserve access to verified live parses without treating
                    // old hydrated summaries as recovered history.
                    return Ok(self
                        .full_session_fallback
                        .iter()
                        .filter(|entry| {
                            entry.source_availability == SourceAvailability::Present
                                && self.may_publish_history(entry.value())
                        })
                        .map(|entry| SessionSummary::of(entry.value()))
                        .collect());
                }
            },
            None => HashMap::new(),
        };
        for entry in &self.sessions {
            if !summaries.contains_key(entry.key()) || self.ledger_is_stale(entry.key()) {
                summaries.insert(entry.key().clone(), entry.summary.clone());
            }
        }
        Ok(summaries.into_values().collect())
    }

    /// Serialize summary events with purge removal. A parsed result may have
    /// been superseded or erased between insertion and the event callback.
    pub fn with_current_summary<T>(
        &self,
        summary: &SessionSummary,
        emit: impl FnOnce() -> T,
    ) -> Option<T> {
        let _publication = self.history_publication.lock().unwrap();
        let current = self
            .sessions
            .get(&summary.storage_id)
            .is_some_and(|entry| entry.summary == *summary);
        current.then(emit)
    }

    pub fn purge_retained_history(
        self: &Arc<Self>,
        preview: &crate::history_store::PurgePreview,
        mut on_removed: impl FnMut(&str),
    ) -> anyhow::Result<crate::history_store::PurgeResult> {
        let _reservation = self.try_begin_rebuild().map_err(anyhow::Error::msg)?;
        let _publication = self.history_publication.lock().unwrap();
        let history = self
            .history_ready()
            .ok_or_else(|| anyhow::anyhow!("history is unavailable"))?;
        let result = history.purge_retained(preview, Utc::now())?;
        let removed: HashSet<&str> = result.removed_keys.iter().map(String::as_str).collect();
        for key in &result.removed_keys {
            self.sessions.remove(key);
            self.full_session_fallback.remove(key);
            self.ledger_stale.remove(key);
            self.rollup_deferred_stale.remove(key);
            self.quota_points_index.remove_session(key);
        }
        self.session_paths
            .retain(|_, value| !removed.contains(value.storage_id.as_str()));
        let active_paths: HashSet<String> = self
            .session_paths
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        self.transcript_observations
            .retain(|path, _| active_paths.contains(path));
        self.touch_sessions_generation();
        for key in &result.removed_keys {
            on_removed(key);
        }
        Ok(result)
    }

    pub fn remove_session_path(&self, path: &Path) -> Option<String> {
        self.session_paths
            .remove(&path_key(path))
            .map(|(_, removed)| removed.storage_id)
    }

    pub fn external_events_snapshot(&self) -> Vec<ExternalEvent> {
        self.external_events.lock().unwrap().snapshot()
    }

    pub fn push_external_event(&self, event: ExternalEvent) {
        self.external_events.lock().unwrap().extend([event]);
    }

    pub fn extend_external_events(&self, events: impl IntoIterator<Item = ExternalEvent>) {
        self.external_events.lock().unwrap().extend(events);
    }

    /// Records the most recently completed scan's counters for the provider
    /// diagnostics report. Overwrites any previous summary.
    pub fn record_scan_report(&self, report: ScanReport) {
        *self.last_scan_report.lock().unwrap() = Some(ScanSummary {
            completed_at: Utc::now(),
            report,
        });
    }

    /// The last completed scan's counters, if any scan has finished yet.
    pub fn last_scan_summary(&self) -> Option<ScanSummary> {
        self.last_scan_report.lock().unwrap().clone()
    }

    /// Marks that `sessions` changed. Every call site that inserts into or
    /// mutates an entry in `sessions` must call this (issue #128) so
    /// [`Self::quota_snapshots`]'s cache knows a recompute is warranted.
    /// Over-invalidating (e.g. on a metadata-only change quota doesn't
    /// care about) is harmless — it only means the next
    /// `get_quota_snapshots` call is eligible to recompute, gated by
    /// [`crate::quota::QUOTA_SNAPSHOT_MIN_RECOMPUTE_INTERVAL`] either way.
    fn touch_sessions_generation(&self) {
        self.sessions_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// The current session-change generation; see
    /// [`Self::touch_sessions_generation`].
    pub fn sessions_generation(&self) -> u64 {
        self.sessions_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The cached quota-config file, loading it from disk on first access.
    /// Only [`Self::set_quota_store`] and [`Self::persist_quota_notification_log`]
    /// replace it thereafter (issues #128, #131).
    pub fn quota_store(&self) -> Arc<crate::quota_store::QuotaStoreFile> {
        let mut cache = self.quota_store_cache.lock().unwrap();
        if let Some(store) = cache.as_ref() {
            return store.clone();
        }
        let store = Arc::new(crate::quota_store::QuotaStoreFile::load());
        *cache = Some(store.clone());
        store
    }

    /// Replaces the cached quota-config file and invalidates the quota
    /// snapshot cache, since `max_cache_age_secs` feeds it directly. The
    /// only caller is `commands::set_quota_config`, immediately after it
    /// persists a new file to disk (issue #128).
    pub fn set_quota_store(&self, store: crate::quota_store::QuotaStoreFile) {
        *self.quota_store_cache.lock().unwrap() = Some(Arc::new(store));
        self.quota_snapshot_cache.invalidate();
    }

    /// Serialize config and alert-log writes; never replace unreadable or
    /// newer stored settings with a default loaded for startup resilience.
    pub fn save_quota_config(
        &self,
        config: crate::quota_store::QuotaConfigWire,
    ) -> Result<crate::quota_store::QuotaConfigWire, String> {
        crate::quota_store::validate_quota_config(&config)?;
        let _evaluation = self.quota_evaluation.lock().unwrap();
        let mut cache = self.quota_store_cache.lock().unwrap();
        let mut store = crate::quota_store::QuotaStoreFile::load_checked()?;
        store.check_revision(config.revision.as_deref())?;
        let policy_changed = store.notifications != config.notifications
            || store.live_account_budgets != config.live_account_budgets;
        store.notification_log.retain(|entry| {
            if entry.dedup_key.starts_with(crate::ambient::PREFIX) {
                return true;
            }
            if let Some(id) = entry
                .dedup_key
                .strip_prefix(crate::quota_store::LIVE_ACCOUNT_LOG_PREFIX)
            {
                let previous = store.live_account_budgets.iter().find(|rule| rule.id == id);
                let next = config
                    .live_account_budgets
                    .iter()
                    .find(|rule| rule.id == id);
                return previous.is_some() && previous == next;
            }
            store
                .budgets
                .iter()
                .find(|budget| budget.id == entry.dedup_key)
                == config
                    .budgets
                    .iter()
                    .find(|budget| budget.id == entry.dedup_key)
                && config
                    .budgets
                    .iter()
                    .any(|budget| budget.id == entry.dedup_key)
        });
        store.budgets = config.budgets;
        store.live_account_budgets = config.live_account_budgets;
        store.notifications = config.notifications;
        store.max_cache_age_secs = config.max_cache_age_secs;
        store
            .save()
            .map_err(|_| "quota configuration could not be saved".to_string())?;
        let wire = crate::quota_store::QuotaConfigWire::from(&store);
        *cache = Some(Arc::new(store));
        if policy_changed {
            let mut runtime = self.ambient.lock().unwrap();
            runtime.initialized = false;
            runtime.policy_baseline = true;
            runtime.budget_checked_at = None;
            runtime.retention = None;
        }
        self.quota_snapshot_cache.invalidate();
        Ok(wire)
    }

    /// Prunes and persists an updated notification dedup log, keeping the
    /// cached quota-config file in sync — deliberately *not* through
    /// [`Self::set_quota_store`], because that also invalidates the quota
    /// snapshot cache. The notification log never feeds
    /// `QuotaPointsIndex`/`quota_snapshots_from_sessions` (only
    /// `max_cache_age_secs` does, and this method never touches that
    /// field), so forcing a recompute here would have nothing new to pick
    /// up. The only caller is `commands::check_quota_alerts` (issue #131):
    /// routing its write through the shared cached store here, instead of
    /// loading and saving its own copy of `quota-v1.json` on every poll, is
    /// what lets that command reuse [`Self::quota_snapshots`] instead of
    /// re-walking the corpus on its own independent polling interval.
    ///
    /// Fails closed like [`commands::set_quota_config`]'s write path: the
    /// in-memory cache is only replaced once the write to disk succeeds, so
    /// a failed save never leaves the cache claiming a log state that was
    /// never actually persisted.
    pub fn persist_quota_notification_log(
        &self,
        notification_log: Vec<crate::quota_store::NotificationLogEntry>,
        now: DateTime<Utc>,
        expected_revision: &str,
    ) -> anyhow::Result<()> {
        let mut cache = self.quota_store_cache.lock().unwrap();
        let mut store =
            crate::quota_store::QuotaStoreFile::load_checked().map_err(anyhow::Error::msg)?;
        store
            .check_revision(Some(expected_revision))
            .map_err(anyhow::Error::msg)?;
        store.notification_log = notification_log;
        store.prune_log(now, chrono::Duration::days(30));
        store.save()?;
        *cache = Some(Arc::new(store));
        Ok(())
    }

    /// Returns every provider's quota snapshot, recomputing from the
    /// incrementally maintained points index only when warranted; see
    /// [`crate::quota::QuotaSnapshotCache`] (issue #128) for the recompute
    /// gate and [`crate::quota::QuotaPointsIndex`] (issue #131) for why this
    /// recompute no longer walks `sessions`.
    pub fn quota_snapshots(
        &self,
        max_cache_age: chrono::Duration,
        now: DateTime<Utc>,
    ) -> Vec<crate::quota::QuotaSnapshot> {
        let generation = self.sessions_generation();
        self.quota_snapshot_cache
            .get_or_recompute(generation, std::time::Instant::now(), || {
                self.quota_points_index.snapshots(now, max_cache_age)
            })
    }
}

fn path_key(path: &Path) -> String {
    crate::paths::normalized_path_key(path, false)
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) fn isolated_test_state() -> AppState {
    AppState {
        sessions: DashMap::new(),
        full_session_fallback: DashMap::new(),
        history: Mutex::new(HistoryReadiness::Unavailable),
        history_ready_cv: Condvar::new(),
        last_history_step: Mutex::new(None),
        history_failure: Mutex::new(None),
        history_scan_generation: AtomicI64::new(0),
        scanned: AtomicBool::new(false),
        scan_done: AtomicUsize::new(0),
        scan_total: AtomicUsize::new(0),
        scan_elapsed_ms: AtomicU64::new(0),
        cold_reason: Mutex::new(None),
        durable_writers: Mutex::new(DurableWriters::default()),
        durable_writers_cv: Condvar::new(),
        rebuild_cancel_requested: AtomicBool::new(false),
        rebuild_status: Mutex::new(HistoryRebuildSnapshot::default()),
        scan_generation: AtomicU64::new(1),
        instruction_scan_generation: AtomicU64::new(0),
        config_transition: Mutex::new(()),
        history_publication: Mutex::new(()),
        history_exclusions: Mutex::new(crate::history_store::ExclusionCache::default()),
        pending_purge: Mutex::new(None),
        scan_write_lock: ScanWriteLockStats::default(),
        watcher: Mutex::new(None),
        config_watcher: Mutex::new(None),
        instruction_paths: Mutex::new(HashSet::new()),
        session_paths: DashMap::new(),
        transcript_observations: DashMap::new(),
        ledger_stale: DashMap::new(),
        rollup_deferred_stale: DashMap::new(),
        external_events: Mutex::new(ExternalEventStore::new(Vec::new())),
        performance: crate::performance::PerformanceRecorder::default(),
        tray: Mutex::new(None),
        backup_search: Arc::new(crate::backup_discovery::BackupSearch::default()),
        tray_available: AtomicBool::new(false),
        last_scan_report: Mutex::new(None),
        sessions_generation: AtomicU64::new(0),
        quota_store_cache: Mutex::new(None),
        quota_snapshot_cache: crate::quota::QuotaSnapshotCache::new(),
        attention: crate::attention::AttentionService::default(),
        ambient: Mutex::new(crate::ambient::Runtime::default()),
        live_quota: Arc::new(crate::quota_accounts::LiveQuotaService::default()),
        provider_status: Arc::new(crate::provider_status::ProviderStatusService::default()),
        quota_evaluation: Mutex::new(()),
        quota_points_index: crate::quota::QuotaPointsIndex::new(),
    }
}

// Constructing the full Tauri/Wry AppState in a Windows unit-test binary
// eagerly links GUI entry points before the Rust test harness starts. CI runs
// these platform-independent state-machine tests on Linux; Windows still
// compiles the production paths and exercises parser/cache integration tests.
#[cfg(all(test, not(windows)))]
mod tests {
    use super::isolated_test_state as state;
    use super::*;
    use crate::model::TokenTotals;
    use crate::provider::codex_provider_id;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[test]
    fn transcript_ownership_rejects_stale_removed_and_displaced_sources() {
        let state = state();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("synthetic.jsonl");
        let mut original = session("original", 0);
        original.file_path = path.to_string_lossy().into_owned();
        let id = original.effective_storage_id();
        state.publish_watched_session(&path, original.clone());
        assert_eq!(
            state.registered_transcript_source(&id).unwrap().identity,
            id
        );
        let generation = state.current_scan_generation();
        state.record_transcript_observation(generation + 1, &path, Some("untrusted".into()));
        assert!(state.transcript_observation(&id, &path).is_none());
        state.record_transcript_observation(generation, &path, Some("observed".into()));
        assert_eq!(
            state.transcript_observation(&id, &path).as_deref(),
            Some("observed")
        );
        state.advance_scan_generation();
        assert!(state.registered_transcript_source(&id).is_none());
        assert!(state.transcript_observation(&id, &path).is_none());
        state.publish_watched_session(&path, original);
        assert!(state.transcript_observation(&id, &path).is_none());
        state.record_transcript_observation(
            state.current_scan_generation(),
            &path,
            Some("fresh".into()),
        );
        state.mark_source_missing(&path);
        assert!(state.sessions.contains_key(&id));
        assert!(state.registered_transcript_source(&id).is_none());
        assert!(state.transcript_observation(&id, &path).is_none());
        let mut replacement = session("replacement", 0);
        replacement.file_path = path.to_string_lossy().into_owned();
        let replacement_id = replacement.effective_storage_id();
        state.publish_watched_session(&path, replacement);
        assert!(state.registered_transcript_source(&id).is_none());
        assert!(state.transcript_observation(&id, &path).is_none());
        assert!(state
            .registered_transcript_source(&replacement_id)
            .is_some());
        state.clear_sessions();
        assert!(state
            .registered_transcript_source(&replacement_id)
            .is_none());
        assert!(state
            .transcript_observation(&replacement_id, &path)
            .is_none());
    }

    #[test]
    fn registered_claude_subagents_keep_parent_namespaced_identity() {
        let state = state();
        let root = tempfile::tempdir().unwrap();
        for parent in [Some("parent"), None] {
            let path = root.path().join(if parent.is_some() {
                "agent-one.jsonl"
            } else {
                "agent-two.jsonl"
            });
            let mut agent = session("agent", 0);
            agent.harness = crate::provider::claude_code_provider_id();
            agent.source = Some("subagent".into());
            agent.parent_thread_id = parent.map(str::to_owned);
            agent.storage_id = parent
                .map(|parent| crate::model::storage_id_for_claude_subagent(parent, &agent.id))
                .unwrap_or_else(|| crate::model::storage_id_for_session(&agent.harness, &agent.id));
            agent.file_path = path.to_string_lossy().into_owned();
            let id = agent.effective_storage_id();
            state.publish_watched_session(&path, agent);
            assert_eq!(
                state.registered_transcript_source(&id).unwrap().identity,
                id
            );
        }
    }

    #[test]
    fn warm_hydration_serializes_with_live_updates_and_source_removal() {
        use std::sync::mpsc;
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let history =
            Arc::new(HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap());
        let path = directory.path().join("live.jsonl");
        let removed_path = directory.path().join("removed.jsonl");
        let original = session("warm-live", 1);
        let removed = session("warm-removed", 1);
        let key = history.observe(&path, &original, 1).unwrap().key;
        let removed_key = history.observe(&removed_path, &removed, 1).unwrap().key;
        let state = Arc::new(state());
        state.set_history_ready(Some(history.clone()));

        let (publication_tx, publication_rx) = mpsc::channel();
        let (write_tx, write_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let writer_state = state.clone();
        let writer_history = history.clone();
        let writer = std::thread::spawn(move || {
            // The watcher reconciles a live parse while holding publication.
            // Pause immediately before its durable write so warm hydration
            // contends with exactly that publication -> writer lock order.
            let _publication = writer_state.history_publication.lock().unwrap();
            publication_tx.send(()).unwrap();
            write_rx.recv().unwrap();
            let mut latest = original;
            latest.total_turns = 9;
            latest.last_event_at += chrono::Duration::seconds(1);
            let reconciled = writer_state.reconcile_session_at_generation(&path, latest, 1, false);
            writer_state.apply_loaded_session_inner(
                writer_history
                    .load_one(&reconciled.session.storage_id)
                    .unwrap(),
            );
            let missing = writer_history
                .mark_path_missing(&removed_path)
                .unwrap()
                .unwrap();
            writer_state.apply_loaded_session_inner(missing);
            finished_tx.send(()).unwrap();
        });
        publication_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (hydrated_tx, hydrated_rx) = mpsc::channel();
        let hydration_state = state.clone();
        let hydration = std::thread::spawn(move || {
            // Keep the isolated database alive if the bounded deadlock check
            // fails; detached blocked workers must not touch a removed file.
            started_tx.send(()).unwrap();
            hydrated_tx.send(hydration_state.hydrate_history()).unwrap();
            directory
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(hydrated_rx
            .recv_timeout(Duration::from_millis(200))
            .is_err());
        write_tx.send(()).unwrap();
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("warm hydration must not hold the writer while waiting for publication");
        assert_eq!(
            hydrated_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .sessions,
            2
        );
        writer.join().unwrap();
        let _directory = hydration.join().unwrap();

        assert_eq!(history.load_one(&key).unwrap().session.total_turns, 9);
        assert_eq!(state.sessions.get(&key).unwrap().summary.total_turns, 9);
        assert_eq!(
            history
                .load_one(&removed_key)
                .unwrap()
                .session
                .source_availability,
            SourceAvailability::Missing
        );
        assert_eq!(
            state
                .sessions
                .get(&removed_key)
                .unwrap()
                .summary
                .source_availability,
            SourceAvailability::Missing
        );
    }

    #[test]
    fn retention_purge_rejects_stale_publication_and_summary_events() {
        let directory = tempfile::tempdir().unwrap();
        let history =
            Arc::new(HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap());
        let path = directory.path().join("source.jsonl");
        let mut original = session("purge-publication", 1);
        original.started_at = "2026-01-01T00:00:00Z".parse().unwrap();
        original.last_event_at = original.started_at;
        let key = history.observe(&path, &original, 1).unwrap().key;
        history.mark_path_missing(&path).unwrap();
        history
            .set_retention_policy(&crate::history_store::RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let state = Arc::new(state());
        state.set_history_ready(Some(history.clone()));
        let old = state.sessions.get(&key).unwrap().summary.clone();
        let mut removed = Vec::new();
        let preview = history.preview_purge(Utc::now()).unwrap();
        state
            .purge_retained_history(&preview, |key| removed.push(key.to_owned()))
            .unwrap();
        assert_eq!(removed, vec![key.clone()]);
        assert!(state
            .with_current_summary(&old, || panic!("erased summary event escaped"))
            .is_none());
        assert!(!state.publish_watched_session(&path, original.clone()));
        assert!(!state.publish_scanned_session(
            state.current_scan_generation(),
            &path,
            original.clone()
        ));
        assert!(!state.sessions.contains_key(&key));
        assert!(state
            .full_session(&key)
            .unwrap_err()
            .contains("explicitly purged"));
        let mut fresh = original;
        fresh.started_at += chrono::Duration::days(1);
        fresh.last_event_at = fresh.started_at;
        let reconciled = state.reconcile_observed_session(&path, fresh);
        assert!(state.publish_watched_session(&path, reconciled.session));
        let summary = state.sessions.get(&key).unwrap().summary.clone();
        assert_eq!(
            state.with_current_summary(&summary, || "fresh event"),
            Some("fresh event")
        );
        assert!(state
            .with_current_summary(&old, || panic!("old identity event replaced fresh history"))
            .is_none());
        state.mark_source_missing(&path);
        let second_preview = history.preview_purge(Utc::now()).unwrap();
        assert_eq!(second_preview.sessions, 1);
        state
            .purge_retained_history(&second_preview, |_| {})
            .unwrap();
        assert_eq!(history.retention_status().unwrap().purged_sessions, 2);
    }

    #[test]
    fn retention_unavailable_publication_cannot_revive_erased_copy_before_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.sqlite3");
        let history = Arc::new(HistoryStore::open(&database).unwrap());
        let path = directory.path().join("old.jsonl");
        let mut original = session("erased-before-unavailable", 1);
        original.started_at = "2026-01-01T00:00:00Z".parse().unwrap();
        original.last_event_at = original.started_at;
        history.observe(&path, &original, 1).unwrap();
        history.mark_path_missing(&path).unwrap();
        history
            .set_retention_policy(&crate::history_store::RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let state = Arc::new(state());
        state.set_history_ready(Some(history.clone()));
        state
            .purge_retained_history(&history.preview_purge(Utc::now()).unwrap(), |_| {})
            .unwrap();
        state.set_history_ready(None);
        drop(history);
        std::fs::write(&database, b"synthetic damaged database").unwrap();
        let copied = directory.path().join("copy-resumed.jsonl");
        let mut resumed = original;
        resumed.total_turns += 1;
        assert!(!state.publish_watched_session(&copied, resumed.clone()));
        assert!(!state.publish_scanned_session(state.current_scan_generation(), &copied, resumed));
        assert!(state.session_summaries().unwrap().is_empty());
        let fresh = session("unpurged-readable", 1);
        assert!(state.publish_watched_session(&directory.path().join("fresh.jsonl"), fresh));
        assert_eq!(state.session_summaries().unwrap().len(), 1);
    }

    fn session(id: &str, turns: u32) -> Session {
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
            started_at: Utc::now(),
            last_event_at: Utc::now(),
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
            total_turns: turns,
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
    fn watcher_touch_prevents_older_bulk_scan_overwrite() {
        let state = state();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        state.publish_watched_session(&path, session("a", 2));
        assert!(!state.publish_scanned_session(1, &path, session("a", 1)));
        assert_eq!(
            state
                .sessions
                .get("codex:thread:a")
                .unwrap()
                .summary
                .total_turns,
            2
        );
    }

    #[test]
    fn stale_scan_generation_cannot_publish_or_complete_new_state() {
        let state = state();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        let stale = state.current_scan_generation();
        state.advance_scan_generation();
        state.clear_sessions();
        assert!(!state.publish_scanned_session(stale, &path, session("a", 1)));
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn instruction_scan_generation_cancels_prior_work() {
        let state = state();
        let first = state.begin_instruction_scan();
        assert!(state.instruction_scan_is_current(first));
        let second = state.begin_instruction_scan();
        assert!(!state.instruction_scan_is_current(first));
        assert!(state.instruction_scan_is_current(second));
        assert_eq!(state.cancel_instruction_scan(), second);
        assert!(!state.instruction_scan_is_current(second));
    }

    #[test]
    fn cancelled_instruction_scan_cannot_repopulate_cleared_paths() {
        let state = state();
        let path = PathBuf::from("C:/projects/removed/AGENTS.md");
        let path_key = path_key(&path);
        let scan = state.begin_instruction_scan();
        assert!(state.publish_instruction_paths_if_current(scan, [path_key.clone()]));
        assert!(state.instruction_path_allowed(&path));

        assert_eq!(state.cancel_instruction_scan_and_clear_paths(), scan);
        assert!(!state.instruction_path_allowed(&path));
        assert!(!state.publish_instruction_paths_if_current(scan, [path_key]));
        assert!(!state.instruction_path_allowed(&path));
    }

    #[test]
    fn removing_bulk_scanned_path_only_removes_the_path_overlay() {
        let state = state();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        assert!(state.publish_scanned_session(1, &path, session("a", 1)));
        assert_eq!(
            state.remove_session_path(&path),
            Some("codex:thread:a".into())
        );
        assert!(state.sessions.contains_key("codex:thread:a"));
    }

    #[test]
    fn removal_tombstone_rejects_late_same_generation_scan_result() {
        let state = state();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        assert!(state.publish_scanned_session(1, &path, session("a", 1)));
        let missing = state
            .mark_source_missing(&path)
            .expect("published path should resolve to a retained session");
        assert_eq!(missing.source_availability, SourceAvailability::Missing);

        // Simulates a scan worker that parsed this file before the watcher
        // remove event but only reached publication afterward.
        assert!(!state.publish_scanned_session(1, &path, session("a", 2)));
        assert_eq!(
            state
                .sessions
                .get("codex:thread:a")
                .unwrap()
                .summary
                .source_availability,
            SourceAvailability::Missing
        );
    }

    #[test]
    fn external_events_are_deduplicated_and_bounded() {
        let state = state();
        for index in 0..=MAX_EXTERNAL_EVENTS {
            state.push_external_event(ExternalEvent {
                id: index.to_string(),
                timestamp: Utc::now(),
                scope: None,
                source: "test".into(),
                kind: "change".into(),
                metadata: Default::default(),
            });
        }
        state.push_external_event(ExternalEvent {
            id: MAX_EXTERNAL_EVENTS.to_string(),
            timestamp: Utc::now(),
            scope: None,
            source: "test".into(),
            kind: "duplicate".into(),
            metadata: Default::default(),
        });
        let events = state.external_events_snapshot();
        assert_eq!(events.len(), MAX_EXTERNAL_EVENTS);
        assert_eq!(events.first().unwrap().id, "1");
        assert_eq!(events.last().unwrap().kind, "change");
    }

    #[test]
    fn history_readiness_starts_pending_and_resolves_to_ready() {
        // Deliberately `AppState::new()`, not the `state()` fixture below:
        // `state()` hardcodes `Unavailable` so the many unrelated tests that
        // use it get a deterministic "no archive, degrade gracefully"
        // fixture without needing a real store. This test exists
        // specifically to prove what the *real* constructor produces (#116:
        // construction must never resolve the archive path itself — only
        // `set_history_ready`, called from a background thread, may decide
        // `Ready`/`Unavailable`), so it has to go through `new()` itself
        // rather than a fixture that already encodes an answer.
        let state = AppState::new();
        assert_eq!(state.history_readiness(), HistoryReadinessKind::Pending);
        assert!(state.history_ready().is_none());

        let directory = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        state.set_history_ready(Some(Arc::new(store)));

        assert_eq!(state.history_readiness(), HistoryReadinessKind::Ready);
        assert!(state.history_ready().is_some());
    }

    #[test]
    fn reconcile_scanned_batch_if_current_persists_every_item_in_one_transaction() {
        // Issue #132: the batch write path. Every item that passes the
        // eligibility check must come back reconciled, and — since this is
        // the bulk-scan path — routed to in-memory aggregation
        // (`ledger_is_stale`) until the scan's rollup rebuild runs.
        let state = AppState::new();
        let directory = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        state.set_history_ready(Some(Arc::new(store)));

        let generation = state.current_scan_generation();
        let items = vec![
            (PathBuf::from("C:/sessions/a.jsonl"), session("a", 1)),
            (PathBuf::from("C:/sessions/b.jsonl"), session("b", 2)),
        ];
        let results = state.reconcile_scanned_batch_if_current(generation, Some(1), items);
        assert_eq!(results.len(), 2);
        for (_path, reconciled) in &results {
            assert!(
                state.ledger_is_stale(&reconciled.session.storage_id),
                "a freshly bulk-written session must be ledger-stale (rollup-deferred) \
                 until the scan rebuilds rollups"
            );
        }
    }

    #[test]
    fn reconcile_scanned_batch_if_current_corrects_a_removal_that_raced_the_batch_commit() {
        // Issue #132: `reconcile_scanned_batch_if_current`'s doc comment
        // describes a real race — a watcher removal landing between a
        // path's eligibility reservation and the batch's commit — and the
        // post-commit correction pass (`reconcile_removals_racing_batch_commit`)
        // that closes it. A unit test cannot inject a genuinely concurrent
        // watcher thread mid-transaction, so this drives the same two
        // halves in sequence: write the batch (establishing a durable
        // `Present` row), simulate the watcher's tombstone exactly as
        // `mark_source_missing` sets it, then invoke the same correction
        // pass the batch path always runs and assert it restores `Missing`
        // both durably and in `state.sessions`.
        let state = AppState::new();
        let directory = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        state.set_history_ready(Some(Arc::new(store)));

        let generation = state.current_scan_generation();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        let items = vec![(path.clone(), session("a", 1))];
        let results = state.reconcile_scanned_batch_if_current(generation, Some(1), items);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].1.session.source_availability,
            SourceAvailability::Present
        );
        let key_for_lookup = results[0].1.session.storage_id.clone();

        // Simulate the watcher's tombstone landing in the race window —
        // the same mutation `mark_source_missing` performs to
        // `session_paths`, without separately duplicating its own durable
        // write here (that write is exactly what this test proves the
        // correction pass substitutes for).
        let tombstone_key = path_key(&path);
        state
            .session_paths
            .entry(tombstone_key)
            .and_modify(|entry| {
                entry.generation = generation;
                entry.watcher_touched = true;
                entry.removed = true;
            });

        let history = state.history_ready().unwrap();
        state.reconcile_removals_racing_batch_commit(
            generation,
            &history,
            std::slice::from_ref(&path),
        );

        assert!(
            !state
                .sessions
                .get(&key_for_lookup)
                .is_some_and(
                    |entry| entry.summary.source_availability == SourceAvailability::Present
                ),
            "the corrected session must not still read Present in the live projection"
        );
        let corrected = history
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|stored| stored.session.id == "a")
            .expect("the durable session must still be archived, just marked missing");
        assert_eq!(
            corrected.session.source_availability,
            SourceAvailability::Missing
        );
    }

    #[test]
    fn reconcile_scanned_batch_if_current_drops_everything_for_a_stale_generation() {
        let state = AppState::new();
        let stale = state.current_scan_generation();
        state.advance_scan_generation();
        let items = vec![(PathBuf::from("C:/sessions/a.jsonl"), session("a", 1))];
        let results = state.reconcile_scanned_batch_if_current(stale, None, items);
        assert!(results.is_empty());
    }

    #[test]
    fn reconcile_scanned_batch_if_current_skips_an_item_the_watcher_already_touched() {
        // Mirrors `watcher_touch_prevents_older_bulk_scan_overwrite`'s intent
        // for the batch path: a same-generation watcher touch wins over a
        // batched scan result for the same path, exactly like the
        // single-item path.
        let state = state();
        let path = PathBuf::from("C:/sessions/a.jsonl");
        state.publish_watched_session(&path, session("a", 5));
        let generation = state.current_scan_generation();
        let items = vec![(path, session("a", 1))];
        let results = state.reconcile_scanned_batch_if_current(generation, None, items);
        assert!(results.is_empty());
    }

    /// Issue #176: the two writers that rewrite `durable_sessions` must not
    /// overlap. A scan replaying a cached pre-#153 session can otherwise
    /// land after a rebuild has written the collapsed one for the same key,
    /// making the final state depend on interleaving — and the rebuild's
    /// before/after byte evidence would be measuring a ledger another
    /// writer is changing underneath it.
    /// Issue #182: the scan write lock had no instrumentation at all, which
    /// is why the two explanations for the ~1,491 MB scan peak could not be
    /// separated. This pins that the counters actually observe contention
    /// rather than merely existing — a `max_waiters` stuck at 1 would look
    /// exactly like "no queueing happens", which is one of the two answers
    /// the recording is supposed to distinguish.
    #[test]
    fn the_scan_write_lock_records_contention_it_actually_sees() {
        let state = Arc::new(AppState::new());
        let stats = &state.scan_write_lock;

        // One holder, several waiters, released only once they are all
        // queued — so `max_waiters` has something real to observe.
        let held = state.config_transition.lock().unwrap();

        const WAITERS: usize = 3;
        let handles: Vec<_> = (0..WAITERS)
            .map(|_| {
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    // Same instrumented sequence `reconcile_scanned_batch_if_current`
                    // performs around its acquisition.
                    let waiters = state
                        .scan_write_lock
                        .waiting_now
                        .fetch_add(1, Ordering::Relaxed)
                        + 1;
                    state
                        .scan_write_lock
                        .max_waiters
                        .fetch_max(waiters, Ordering::Relaxed);
                    let started = std::time::Instant::now();
                    let guard = state.config_transition.lock().unwrap();
                    state
                        .scan_write_lock
                        .waiting_now
                        .fetch_sub(1, Ordering::Relaxed);
                    state
                        .scan_write_lock
                        .acquisitions
                        .fetch_add(1, Ordering::Relaxed);
                    state
                        .scan_write_lock
                        .wait_total_us
                        .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                    drop(guard);
                })
            })
            .collect();

        // Wait for all of them to be queued before releasing, so the
        // observation is deterministic rather than a race the test usually
        // wins.
        while stats.waiting_now.load(Ordering::Relaxed) < WAITERS {
            std::thread::yield_now();
        }
        drop(held);
        for handle in handles {
            handle.join().expect("waiter thread");
        }

        assert_eq!(stats.acquisitions.load(Ordering::Relaxed), WAITERS as u64);
        assert_eq!(
            stats.max_waiters.load(Ordering::Relaxed),
            WAITERS,
            "the waiter count must reflect workers actually queued at once"
        );
        assert!(
            stats.wait_total_us.load(Ordering::Relaxed) > 0,
            "waiting behind a held lock must register as wait time"
        );
    }

    /// In-lock allocation is absent, not zero, when heap tracking is off —
    /// which is the default. A `0` would read as "allocated nothing under
    /// the lock", the opposite of what an unmeasured field means, and it is
    /// one of the two numbers the queue-versus-window question turns on.
    #[test]
    fn write_lock_metadata_reports_unmeasured_allocation_as_unavailable() {
        let state = AppState::new();
        let metadata: std::collections::BTreeMap<String, String> =
            state.scan_write_lock.metadata().into_iter().collect();

        assert_eq!(metadata["in_lock_alloc_bytes"], "unavailable");
        assert_eq!(metadata["acquisitions"], "0");
        assert_eq!(metadata["max_waiters"], "0");
    }

    /// The counters describe one scan, so a new scan must not inherit the
    /// previous one's totals.
    #[test]
    fn resetting_the_write_lock_stats_clears_the_previous_scans_totals() {
        let state = AppState::new();
        state
            .scan_write_lock
            .acquisitions
            .store(41, Ordering::Relaxed);
        state
            .scan_write_lock
            .wait_total_us
            .store(1_000, Ordering::Relaxed);
        state
            .scan_write_lock
            .max_waiters
            .store(7, Ordering::Relaxed);

        state.scan_write_lock.reset();

        let metadata: std::collections::BTreeMap<String, String> =
            state.scan_write_lock.metadata().into_iter().collect();
        assert_eq!(metadata["acquisitions"], "0");
        assert_eq!(metadata["wait_total_ms"], "0.000");
        assert_eq!(metadata["max_waiters"], "0");
    }

    #[test]
    fn a_rebuild_is_refused_while_a_bulk_scan_holds_the_write_path() {
        let state = Arc::new(AppState::new());
        let scan = state.begin_scan_after_any_rebuild();

        let refusal = state
            .try_begin_rebuild()
            .expect_err("a rebuild must not start while a scan is writing");
        // Surfaced verbatim in Settings, so it has to tell a user what to
        // do rather than name an internal flag.
        assert!(
            refusal.contains("scan is running"),
            "unhelpful refusal text: {refusal}"
        );

        drop(scan);
        assert!(
            state.try_begin_rebuild().is_ok(),
            "the scan's guard must release the write path when dropped"
        );
    }

    #[test]
    fn a_second_rebuild_is_still_refused_while_one_is_running() {
        let state = Arc::new(AppState::new());
        let first = state.try_begin_rebuild().expect("first rebuild");

        let refusal = state.try_begin_rebuild().expect_err("second rebuild");
        assert!(refusal.contains("already running"), "{refusal}");

        drop(first);
        assert!(state.try_begin_rebuild().is_ok());
    }

    /// The reason the reservation is an RAII guard rather than a flag
    /// cleared on the success path: the rebuild thread returns early when
    /// the archive is unavailable, can be cancelled, and can panic. Any of
    /// those leaking the reservation would leave the app refusing every
    /// later rebuild until restart.
    #[test]
    fn a_panicking_writer_still_releases_the_write_path() {
        let state = Arc::new(AppState::new());

        let panicking_state = Arc::clone(&state);
        let panicked = std::thread::spawn(move || {
            let _rebuild = panicking_state.try_begin_rebuild().expect("rebuild");
            panic!("rebuild thread died");
        })
        .join();
        assert!(panicked.is_err(), "the test thread was supposed to panic");

        assert!(
            state.try_begin_rebuild().is_ok(),
            "a panicked rebuild must not wedge the write path shut"
        );
    }

    /// The deliberate asymmetry with a rebuild's refusal: a scan is
    /// automatic (startup, and every settings change that alters the source
    /// roots), so refusing it would silently drop the work that makes a
    /// configuration change take effect. It waits instead.
    #[test]
    fn a_scan_waits_for_an_in_flight_rebuild_rather_than_being_refused() {
        let state = Arc::new(AppState::new());
        let rebuild = state.try_begin_rebuild().expect("rebuild");

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let scan_state = Arc::clone(&state);
        let scan = std::thread::spawn(move || {
            let guard = scan_state.begin_scan_after_any_rebuild();
            started_tx.send(()).expect("report scan start");
            guard
        });

        // Still blocked while the rebuild holds the path. A timeout rather
        // than an instantaneous check: the scan thread needs a moment to
        // reach the wait at all, and this must fail if it sails past it.
        assert!(
            started_rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the scan started writing while a rebuild was still running"
        );

        drop(rebuild);

        started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the scan must proceed once the rebuild releases the path");
        let scan_guard = scan.join().expect("scan thread");

        // And the scan now holds it, so the next rebuild is refused.
        assert!(state.try_begin_rebuild().is_err());
        drop(scan_guard);
        assert!(state.try_begin_rebuild().is_ok());
    }

    #[test]
    fn ledger_is_stale_reflects_a_deferred_rollup_until_the_scan_finalizes_it() {
        // Issue #132's crash-safety-adjacent correctness property: between a
        // bulk write and the scan's rollup rebuild, `sessions_in_ranges`
        // must not serve a rollup-backed answer for a session whose rollups
        // are known to be behind its facts — `ledger_is_stale` is what
        // routes it to the always-accurate in-memory fallback instead.
        // `finalize_bulk_scan_rollups` (the scan-completion call) must clear
        // that once the rebuild actually runs.
        let state = AppState::new();
        let directory = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
        state.set_history_ready(Some(Arc::new(store)));

        let generation = state.current_scan_generation();
        let items = vec![(PathBuf::from("C:/sessions/a.jsonl"), session("a", 1))];
        let results = state.reconcile_scanned_batch_if_current(generation, Some(1), items);
        assert_eq!(results.len(), 1);
        let key = results[0].1.session.storage_id.clone();
        assert!(state.ledger_is_stale(&key));

        state.finalize_bulk_scan_rollups();
        assert!(!state.ledger_is_stale(&key));
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_reconcile_scanned_batch_vs_single_item_includes_config_transition() {
        // Issue #132 follow-up: `history_store::tests::probe_bulk_scan_write_serialization_before_and_after`
        // isolates `HistoryStore`'s write path alone (measured there:
        // 1.70x) and does not include `config_transition`'s collapse from
        // one process-wide mutex acquisition per session
        // (`reconcile_scanned_session_if_current`) to one per batch
        // (`reconcile_scanned_batch_if_current`) — both already defer
        // rollups identically (`bulk = true` either way), so the only
        // orchestration-layer difference this isolates is that lock-
        // acquisition count, plus the shape of the per-item
        // `session_paths` DashMap bookkeeping around it. Combine this
        // number with the `HistoryStore`-level probe's for the full
        // picture; neither one alone is "the" #132 number.
        const SESSIONS: usize = 4_000;
        const WORKERS: usize = 8;
        const BATCH_SIZE: usize = 64;

        let run = |label: &str, batched: bool| -> std::time::Duration {
            let state = Arc::new(AppState::new());
            let directory = tempfile::tempdir().unwrap();
            let store = HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap();
            state.set_history_ready(Some(Arc::new(store)));
            let generation = state.current_scan_generation();
            let chunk = SESSIONS.div_ceil(WORKERS);

            let started = std::time::Instant::now();
            std::thread::scope(|scope| {
                for worker in 0..WORKERS {
                    let state = state.clone();
                    let start = worker * chunk;
                    let end = ((worker + 1) * chunk).min(SESSIONS);
                    scope.spawn(move || {
                        if batched {
                            let mut index = start;
                            while index < end {
                                let batch_end = (index + BATCH_SIZE).min(end);
                                let items: Vec<(PathBuf, Session)> = (index..batch_end)
                                    .map(|n| {
                                        (
                                            PathBuf::from(format!("C:/sessions/probe-{n}.jsonl")),
                                            session(&format!("probe-{n}"), 5),
                                        )
                                    })
                                    .collect();
                                state.reconcile_scanned_batch_if_current(
                                    generation,
                                    Some(1),
                                    items,
                                );
                                index = batch_end;
                            }
                        } else {
                            for n in start..end {
                                let path = PathBuf::from(format!("C:/sessions/probe-{n}.jsonl"));
                                let fixture = session(&format!("probe-{n}"), 5);
                                state.reconcile_scanned_session_if_current(
                                    generation,
                                    &path,
                                    fixture,
                                    Some(1),
                                );
                            }
                        }
                    });
                }
            });
            let elapsed = started.elapsed();
            eprintln!("{label}: {SESSIONS} sessions / {WORKERS} workers in {elapsed:?}");
            elapsed
        };

        let single_item = run(
            "single-item (reconcile_scanned_session_if_current: one config_transition \
             acquisition per session)",
            false,
        );
        let batched = run(
            "batched (reconcile_scanned_batch_if_current: one config_transition \
             acquisition per 64-session batch)",
            true,
        );

        eprintln!(
            "probe summary: single_item={single_item:?} batched={batched:?} speedup={:.2}x",
            single_item.as_secs_f64() / batched.as_secs_f64().max(0.000_001)
        );
    }

    #[test]
    fn history_readiness_resolves_to_unavailable_and_still_degrades_gracefully() {
        // Pending must never be treated like Unavailable by a caller that
        // only checks `history_ready()` while it is transient — but once
        // resolved, Unavailable itself must behave exactly like the
        // pre-#116 "archive never opened" path: observing a session must
        // not panic or block, and the session stays usable in memory.
        // `AppState::new()` so this actually exercises the Pending ->
        // Unavailable transition, not just an already-Unavailable fixture.
        let state = AppState::new();
        assert_eq!(state.history_readiness(), HistoryReadinessKind::Pending);
        state.set_history_ready(None);
        assert_eq!(state.history_readiness(), HistoryReadinessKind::Unavailable);
        assert!(state.history_ready().is_none());

        let path = PathBuf::from("C:/sessions/a.jsonl");
        let reconciled = state.reconcile_observed_session(&path, session("a", 1));
        assert!(reconciled.displaced.is_none());
        assert_eq!(reconciled.session.id, "a");
    }

    #[test]
    fn wait_for_history_ready_blocks_until_set_history_ready_resolves_it() {
        // Same reasoning as above: `AppState::new()`, not `state()`, so the
        // initial `Pending` this asserts is the real constructor's behavior.
        let state = Arc::new(AppState::new());
        assert_eq!(state.history_readiness(), HistoryReadinessKind::Pending);
        let waiter_state = state.clone();
        let waiter = std::thread::spawn(move || waiter_state.wait_for_history_ready());
        // Not required for correctness (set_history_ready always wakes every
        // waiter, however late it arrived) — just makes it likelier this run
        // actually exercises the blocking path rather than winning a race.
        std::thread::sleep(std::time::Duration::from_millis(20));
        state.set_history_ready(None);
        assert_eq!(waiter.join().unwrap(), HistoryReadinessKind::Unavailable);
    }

    // -- check_quota_alerts no longer re-walks the corpus (issue #131,
    //    round two) ------------------------------------------------------

    fn isolated_quota_test(name: &str) -> bool {
        if std::env::var("ODOMETER_QUOTA_TEST_CHILD").as_deref() == Ok(name) {
            return true;
        }
        let config = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("ODOMETER_QUOTA_TEST_CHILD", name)
            .env("XDG_CONFIG_HOME", config.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        false
    }

    #[test]
    fn token_budget_alerts_require_verified_complete_history() {
        // Disk revision verification must use a private config, without
        // process-wide environment mutation during parallel tests.
        if !isolated_quota_test(
            "store::tests::token_budget_alerts_require_verified_complete_history",
        ) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.sqlite3");
        let history = Arc::new(HistoryStore::open(&database).unwrap());
        let state = Arc::new(state());
        let mut observed = session("budget-coverage", 1);
        let now = Utc::now();
        observed.started_at = now - chrono::Duration::minutes(2);
        observed.tokens_total = TokenTotals {
            input_tokens: 100,
            total_tokens: 100,
            ..Default::default()
        };
        observed
            .tokens_history
            .push(crate::model::TokenHistoryPoint {
                timestamp: now - chrono::Duration::minutes(1),
                model: None,
                service_tier: None,
                request_input_tokens: Some(100),
                total_tokens: 100,
                delta: observed.tokens_total.clone(),
            });
        history
            .observe(&directory.path().join("live.jsonl"), &observed, 1)
            .unwrap();
        let mut retained = observed.clone();
        retained.id = "purged-budget-usage".into();
        retained.storage_id = "codex:thread:purged-budget-usage".into();
        retained.started_at = "2026-01-01T12:00:00Z".parse().unwrap();
        retained.last_event_at = retained.started_at;
        retained.tokens_history[0].timestamp = retained.started_at;
        let retained_path = directory.path().join("missing.jsonl");
        history.observe(&retained_path, &retained, 1).unwrap();
        history.mark_path_missing(&retained_path).unwrap();
        history
            .set_retention_policy(&crate::history_store::RetentionPolicy {
                retained_days: Some(1),
            })
            .unwrap();
        state.set_history_ready(Some(history.clone()));
        let mut budgets = crate::quota_store::QuotaStoreFile::default();
        budgets.budgets.push(crate::quota_store::QuotaBudget {
            id: "history-required".into(),
            provider: codex_provider_id(),
            project_key: None,
            unit: crate::quota_store::BudgetUnit::Tokens,
            window_kind: None,
            period_hours: Some(8760),
            threshold: 50.0,
            enabled: true,
        });
        budgets.notifications.enabled = true;
        budgets.save().unwrap();
        state.set_quota_store(budgets.clone());
        assert_eq!(crate::commands::check_quota_alerts_impl(&state).len(), 1);
        state.set_quota_store(budgets.clone());
        state
            .purge_retained_history(&history.preview_purge(now).unwrap(), |_| {})
            .unwrap();
        assert!(!history.has_complete_coverage().unwrap());
        assert_eq!(state.sessions.len(), 1); // Usage above the threshold still exists.
        assert!(crate::commands::check_quota_alerts_impl(&state).is_empty());
        assert!(state.quota_store().notification_log.is_empty());
        std::fs::write(
            directory.path().join("history.sqlite3.exclusions.jsonl"),
            b"unverified journal\n",
        )
        .unwrap();
        assert!(crate::commands::check_quota_alerts_impl(&state).is_empty());
        state.set_history_ready(None);
        state.set_quota_store(budgets);
        assert!(crate::commands::check_quota_alerts_impl(&state).is_empty());
        assert!(state.quota_store().notification_log.is_empty());
    }

    #[test]
    fn check_quota_alerts_with_a_configured_budget_reads_the_points_index_not_the_corpus() {
        // `check_quota_alerts` used to build `Vec<QuotaSnapshot>` by walking
        // every session directly and independently of
        // `get_quota_snapshots`'s cache/index — invisible in a recording
        // taken with no budgets configured, live the moment a budget is.
        //
        // This is the "counting stand-in" equivalent for a function that
        // does not take an injectable compute closure: insert sessions
        // carrying real rate-limit data straight into `state.sessions`,
        // deliberately bypassing `publish_watched_session` (and therefore
        // `QuotaPointsIndex::update_session`) the way every real call site
        // in this file no longer does. The old, buggy implementation read
        // `state.sessions` directly and would have picked this data up
        // regardless. The current one reads only
        // `AppState::quota_snapshots`, which is backed by the points index
        // — so a budget evaluated against data that only ever landed in
        // `state.sessions` must see nothing, proving the corpus itself was
        // never walked.
        let state = state();
        let now = Utc::now();
        for i in 0..50 {
            let mut session = session(&format!("s{i}"), 1);
            session.last_event_at = now;
            session.rate_limits_history = vec![crate::model::RateLimitSnapshotPoint {
                timestamp: now,
                turn_id: None,
                limit_id: None,
                primary: Some(crate::model::RateLimitWindow {
                    used_percent: 90.0,
                    window_minutes: Some(300),
                    resets_at: Some(now + chrono::Duration::hours(5)),
                }),
                secondary: None,
                run_started_at: None,
                observation_count: 1,
            }];
            state.sessions.insert(
                session.effective_storage_id(),
                Arc::new(crate::model::ResidentSession::of(&session)),
            );
        }

        let mut store = crate::quota_store::QuotaStoreFile::default();
        store.budgets.push(crate::quota_store::QuotaBudget {
            id: "b1".to_string(),
            provider: codex_provider_id(),
            project_key: None,
            unit: crate::quota_store::BudgetUnit::PercentOfWindow,
            window_kind: Some("burst".to_string()),
            period_hours: None,
            threshold: 50.0,
            enabled: true,
        });
        store.notifications.enabled = true;
        state.set_quota_store(store);

        let alerts = crate::commands::check_quota_alerts_impl(&state);
        assert!(
            alerts.is_empty(),
            "an alert here would mean check_quota_alerts saw the 90%-used data that only ever \
             landed in state.sessions, i.e. it walked the corpus directly again instead of \
             reading the points index"
        );
    }
    #[test]
    fn budget_finalization_rejects_purge_or_replacement_after_queries() {
        if !isolated_quota_test(
            "store::tests::budget_finalization_rejects_purge_or_replacement_after_queries",
        ) {
            return;
        }
        use crate::quota_store::{BudgetUnit, QuotaBudget};
        let state = Arc::new(state());
        let directory = tempfile::tempdir().unwrap();
        let history =
            Arc::new(HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap());
        let now = Utc::now();
        let mut observed = session("finalize-budget", 1);
        observed.started_at = now - chrono::Duration::days(10);
        observed.last_event_at = observed.started_at;
        observed.tokens_total = TokenTotals {
            input_tokens: 1_000_000,
            total_tokens: 1_000_000,
            ..Default::default()
        };
        observed
            .tokens_history
            .push(crate::model::TokenHistoryPoint {
                timestamp: observed.started_at,
                model: Some("gpt-5.4".into()),
                service_tier: None,
                request_input_tokens: Some(1_000_000),
                total_tokens: 1_000_000,
                delta: observed.tokens_total.clone(),
            });
        let source = directory.path().join("synthetic.jsonl");
        history.observe(&source, &observed, 1).unwrap();
        history.mark_path_missing(&source).unwrap();
        state.set_history_ready(Some(history.clone()));
        let mut budgets = vec![QuotaBudget {
            id: "tokens".into(),
            provider: codex_provider_id(),
            project_key: None,
            unit: BudgetUnit::Tokens,
            window_kind: None,
            period_hours: Some(8760),
            threshold: 1.0,
            enabled: true,
        }];
        budgets.push(QuotaBudget {
            id: "usd".into(),
            unit: BudgetUnit::Usd,
            ..budgets[0].clone()
        });
        let mut statuses = crate::commands::quota_budget_statuses(
            &state,
            &budgets,
            now,
            chrono::Duration::hours(1),
        );
        assert!(
            statuses
                .iter()
                .all(|status| status.current_value.is_some_and(|value| value > 1.0)),
            "{statuses:?}"
        );
        budgets.push(QuotaBudget {
            id: "provider-window".into(),
            unit: BudgetUnit::PercentOfWindow,
            window_kind: Some("weekly".into()),
            period_hours: None,
            threshold: 50.0,
            ..budgets[0].clone()
        });
        statuses.push(crate::quota::QuotaBudgetStatus {
            budget_id: "provider-window".into(),
            current_value: Some(25.0),
            unavailable: None,
        });
        budgets.push(QuotaBudget {
            id: "disabled".into(),
            enabled: false,
            ..budgets[0].clone()
        });
        statuses.push(crate::quota::QuotaBudgetStatus {
            budget_id: "disabled".into(),
            current_value: None,
            unavailable: Some("disabled"),
        });
        let original = statuses.clone();
        let from_ms = (now - chrono::Duration::hours(8760)).timestamp_millis();
        let proof = history.accounting_coverage_since(from_ms).unwrap().unwrap();
        let proofs = vec![
            Some((from_ms, proof.clone())),
            Some((from_ms, proof)),
            None,
            None,
        ];
        let keys = vec![
            vec![observed.effective_storage_id()],
            vec![observed.effective_storage_id()],
            Vec::new(),
            Vec::new(),
        ];
        let durable_projects = history.session_project_rows().unwrap();
        let project_scope = crate::commands::ProjectBudgetScope {
            sessions: history.list_session_project_overrides().unwrap(),
            projects: history
                .list_project_overrides()
                .unwrap()
                .into_iter()
                .map(|row| (row.project_key.clone(), row))
                .collect(),
        };
        let generation = state.sessions_generation();
        let key = observed.effective_storage_id();
        state.ledger_stale.insert(key.clone(), ());
        let mut stale_statuses = original.clone();
        crate::commands::finalize_scoped_quota_budget_statuses(
            &state,
            Some(&history),
            &budgets,
            &proofs,
            &keys,
            generation,
            Some(&durable_projects),
            Some(&project_scope),
            &mut stale_statuses,
        );
        assert!(stale_statuses[..2]
            .iter()
            .all(|status| status.current_value.is_none()));
        state.ledger_stale.remove(&key);
        state.touch_sessions_generation();
        let mut changed_statuses = original.clone();
        crate::commands::finalize_scoped_quota_budget_statuses(
            &state,
            Some(&history),
            &budgets,
            &proofs,
            &keys,
            generation,
            Some(&durable_projects),
            Some(&project_scope),
            &mut changed_statuses,
        );
        assert!(changed_statuses[..2]
            .iter()
            .all(|status| status.current_value.is_none()));
        let generation = state.sessions_generation();
        let replacement =
            Arc::new(HistoryStore::open(&directory.path().join("replacement.sqlite3")).unwrap());
        assert!(replacement.has_complete_coverage().unwrap());
        state.set_history_ready(Some(replacement));
        crate::commands::finalize_scoped_quota_budget_statuses(
            &state,
            Some(&history),
            &budgets,
            &proofs,
            &keys,
            generation,
            Some(&durable_projects),
            Some(&project_scope),
            &mut statuses,
        );
        assert!(statuses[..2]
            .iter()
            .all(|status| status.current_value.is_none()
                && status.unavailable == Some("history_unavailable")));
        state.set_history_ready(Some(history.clone()));
        history
            .set_retention_policy(&crate::history_store::RetentionPolicy {
                retained_days: Some(1),
            })
            .unwrap();
        let preview = history.preview_purge(now).unwrap();
        assert_eq!(preview.sessions, 1);
        state.purge_retained_history(&preview, |_| {}).unwrap();
        statuses = original.clone();
        crate::commands::finalize_scoped_quota_budget_statuses(
            &state,
            Some(&history),
            &budgets,
            &proofs,
            &keys,
            generation,
            Some(&durable_projects),
            Some(&project_scope),
            &mut statuses,
        );
        assert!(statuses[..2]
            .iter()
            .all(|status| status.current_value.is_none()
                && status.unavailable == Some("history_unavailable")));
        assert_eq!(&statuses[2..], &original[2..]);
        let evaluations: Vec<_> = budgets
            .iter()
            .zip(&statuses)
            .map(|(budget, status)| crate::quota::BudgetEvaluation {
                budget,
                current_value: status.current_value,
            })
            .collect();
        let log = vec![crate::quota_store::NotificationLogEntry {
            dedup_key: "tokens".into(),
            fired_at: now,
            notice: None,
        }];
        let (alerts, next_log) = crate::quota::evaluate_alerts(
            &evaluations,
            &crate::quota_store::NotificationSettings {
                enabled: true,
                quiet_hours: None,
                ambient: Default::default(),
            },
            &log,
            now,
            12,
        );
        assert!(alerts.is_empty());
        assert_eq!(
            next_log, log,
            "unavailable history must not consume or rearm a crossing"
        );
    }

    #[test]
    fn token_and_usd_budgets_use_only_proven_post_purge_windows() {
        if !isolated_quota_test(
            "store::tests::token_and_usd_budgets_use_only_proven_post_purge_windows",
        ) {
            return;
        }
        use crate::quota_store::{BudgetUnit, QuotaBudget};
        let state = Arc::new(state());
        let directory = tempfile::tempdir().unwrap();
        let history =
            Arc::new(HistoryStore::open(&directory.path().join("history.sqlite3")).unwrap());
        let now = Utc::now();
        for (id, age_hours, missing) in [("old", 60 * 24, true), ("recent", 1, false)] {
            let mut observed = session(id, 1);
            observed.started_at = now - chrono::Duration::hours(age_hours);
            observed.last_event_at = observed.started_at;
            observed.tokens_total = TokenTotals {
                input_tokens: 1_000_000,
                total_tokens: 1_000_000,
                ..Default::default()
            };
            observed
                .tokens_history
                .push(crate::model::TokenHistoryPoint {
                    timestamp: observed.started_at,
                    model: Some("gpt-5.4".into()),
                    service_tier: None,
                    request_input_tokens: Some(1_000_000),
                    total_tokens: 1_000_000,
                    delta: observed.tokens_total.clone(),
                });
            let path = directory.path().join(format!("{id}.jsonl"));
            history.observe(&path, &observed, 1).unwrap();
            if missing {
                history.mark_path_missing(&path).unwrap();
            }
        }
        state.set_history_ready(Some(history.clone()));
        history
            .set_retention_policy(&crate::history_store::RetentionPolicy {
                retained_days: Some(30),
            })
            .unwrap();
        let preview = history.preview_purge(now).unwrap();
        assert_eq!(preview.sessions, 1);
        state.purge_retained_history(&preview, |_| {}).unwrap();
        assert!(!history.has_complete_coverage().unwrap());
        let budget = QuotaBudget {
            id: "tokens".into(),
            provider: codex_provider_id(),
            project_key: None,
            unit: BudgetUnit::Tokens,
            window_kind: None,
            period_hours: Some(48),
            threshold: 1.0,
            enabled: true,
        };
        let statuses = crate::commands::quota_budget_statuses(
            &state,
            &[
                budget.clone(),
                QuotaBudget {
                    id: "usd".into(),
                    unit: BudgetUnit::Usd,
                    ..budget.clone()
                },
                QuotaBudget {
                    id: "overlap".into(),
                    period_hours: Some(8760),
                    ..budget
                },
            ],
            now,
            chrono::Duration::hours(1),
        );
        assert_eq!(statuses[0].current_value, Some(1_000_000.0), "{statuses:?}");
        assert!(
            statuses[1].current_value.is_some_and(|value| value > 0.0),
            "{statuses:?}"
        );
        assert_eq!(statuses[2].unavailable, Some("history_unavailable"));
    }

    #[test]
    fn token_and_usd_budgets_withhold_ambiguous_retained_identity() {
        if !isolated_quota_test(
            "store::tests::token_and_usd_budgets_withhold_ambiguous_retained_identity",
        ) {
            return;
        }
        use crate::quota_store::{BudgetUnit, QuotaBudget};
        let state = state();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let history = Arc::new(HistoryStore::open(&path).unwrap());
        let now = Utc::now();
        let event_at = now - chrono::Duration::minutes(30);
        let mut first = session("same-id", 1);
        first.started_at = event_at - chrono::Duration::seconds(1);
        first.last_event_at = event_at;
        first.tokens_total = TokenTotals {
            input_tokens: 1_000_000,
            total_tokens: 1_000_000,
            ..Default::default()
        };
        first.tokens_history.push(crate::model::TokenHistoryPoint {
            timestamp: event_at,
            model: Some("gpt-5.4".into()),
            service_tier: None,
            request_input_tokens: Some(1_000_000),
            total_tokens: 1_000_000,
            delta: first.tokens_total.clone(),
        });
        first.turns.push(crate::model::TurnInfo {
            turn_id: "first".into(),
            ..Default::default()
        });
        let mut second = first.clone();
        second.turns[0].turn_id = "second".into();
        let first_key = history
            .observe(&directory.path().join("first.jsonl"), &first, 1)
            .unwrap()
            .key;
        history
            .observe(&directory.path().join("second.jsonl"), &second, 1)
            .unwrap();
        state.set_history_ready(Some(history));
        let token_budget = QuotaBudget {
            id: "tokens".into(),
            provider: codex_provider_id(),
            project_key: None,
            unit: BudgetUnit::Tokens,
            window_kind: None,
            period_hours: Some(24),
            threshold: 1.0,
            enabled: true,
        };
        let budgets = [
            token_budget.clone(),
            QuotaBudget {
                id: "usd".into(),
                unit: BudgetUnit::Usd,
                ..token_budget
            },
        ];
        let before = crate::commands::quota_budget_statuses(
            &state,
            &budgets,
            now,
            chrono::Duration::hours(1),
        );
        assert_eq!(before[0].current_value, Some(2_000_000.0));
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE durable_sessions SET lifecycle = 'superseded' WHERE session_key = ?1",
                [&first_key],
            )
            .unwrap();
        drop(connection);
        let after = crate::commands::quota_budget_statuses(
            &state,
            &budgets,
            now,
            chrono::Duration::hours(1),
        );
        assert!(after.iter().all(|status| status.current_value.is_none()
            && status.unavailable == Some("history_identity_ambiguous")));
    }

    #[test]
    fn quota_token_budget_counts_retained_ledger_edges_and_respects_project_changes() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let history = Arc::new(HistoryStore::open(&dir.path().join("history.sqlite3")).unwrap());
        let mut fixture = session("budget-retained", 1);
        fixture.project_key = Some("repo:a".into());
        fixture.started_at = "2026-01-01T00:44:00Z".parse().unwrap();
        fixture.last_event_at = "2026-01-01T02:46:00Z".parse().unwrap();
        let mut cumulative = 0;
        for (timestamp, tokens) in [
            ("00:44", 11),
            ("00:45", 13),
            ("01:30", 17),
            ("02:45", 19),
            ("02:46", 23),
        ] {
            cumulative += tokens;
            fixture
                .tokens_history
                .push(crate::model::TokenHistoryPoint {
                    timestamp: format!("2026-01-01T{timestamp}:00Z").parse().unwrap(),
                    model: Some("gpt-5.4".into()),
                    service_tier: None,
                    request_input_tokens: Some(tokens),
                    total_tokens: cumulative,
                    delta: TokenTotals {
                        input_tokens: tokens,
                        total_tokens: tokens,
                        ..Default::default()
                    },
                });
        }
        fixture.tokens_total = TokenTotals {
            input_tokens: cumulative,
            total_tokens: cumulative,
            ..Default::default()
        };
        let path = dir.path().join("synthetic.jsonl");
        let key = history.observe(&path, &fixture, 1).unwrap().key;
        history
            .reassign_session_project(&key, Some("repo:a"))
            .unwrap();
        history.mark_path_missing(&path).unwrap();
        state.set_history_ready(Some(history.clone()));
        state.sessions.clear(); // Deliberately prove no resident hydration is required.
        history.merge_project("repo:a", "repo:canonical").unwrap();
        let now = "2026-01-01T02:45:00Z".parse().unwrap();
        let mut budget = crate::quota_store::QuotaBudget {
            id: "retained".into(),
            provider: codex_provider_id(),
            project_key: Some("repo:canonical".into()),
            unit: crate::quota_store::BudgetUnit::Tokens,
            window_kind: None,
            period_hours: Some(2),
            threshold: 100.0,
            enabled: true,
        };
        let evaluate = |budget: &crate::quota_store::QuotaBudget| {
            crate::commands::quota_budget_statuses(
                &state,
                std::slice::from_ref(budget),
                now,
                chrono::Duration::hours(1),
            )
            .remove(0)
        };
        assert_eq!(
            evaluate(&budget).current_value,
            Some(49.0),
            "inclusive edges plus a whole rollup hour; excludes future usage"
        );
        history
            .reassign_session_project(&key, Some("repo:elsewhere"))
            .unwrap();
        assert_eq!(evaluate(&budget).current_value, Some(0.0));
        budget.project_key = Some("repo:elsewhere".into());
        assert_eq!(evaluate(&budget).current_value, Some(49.0));
        budget.project_key = Some("repo:missing".into());
        assert_eq!(evaluate(&budget).unavailable, Some("project_unavailable"));
        // A readable replacement/purged ledger must not make partial usage
        // appear to be complete budget headroom, for either accounting unit.
        budget.project_key = Some("repo:elsewhere".into());
        rusqlite::Connection::open(dir.path().join("history.sqlite3"))
            .unwrap()
            .execute(
                "UPDATE history_meta SET value='0' WHERE key='coverage_complete'",
                [],
            )
            .unwrap();
        for unit in [
            crate::quota_store::BudgetUnit::Tokens,
            crate::quota_store::BudgetUnit::Usd,
        ] {
            budget.unit = unit;
            let status = evaluate(&budget);
            assert_eq!(
                status.current_value, None,
                "partial history cannot produce budget headroom"
            );
            assert_eq!(status.unavailable, Some("history_unavailable"));
        }
        state.set_history_ready(None);
        assert_eq!(evaluate(&budget).unavailable, Some("history_unavailable"));
    }

    #[test]
    fn overlapping_scans_keep_rebuild_blocked_until_all_finish() {
        let state = Arc::new(AppState::new());
        let scan1 = state.begin_scan_after_any_rebuild();
        let scan2 = state.begin_scan_after_any_rebuild();
        drop(scan1);
        assert!(
            state.try_begin_rebuild().is_err(),
            "rebuild must stay blocked while scan2 is still active"
        );
        drop(scan2);
        assert!(state.try_begin_rebuild().is_ok());
    }

    #[test]
    fn registered_transcript_source_does_not_deadlock_with_publish() {
        use std::sync::atomic::AtomicBool;
        let state = Arc::new(AppState::new());
        let path = PathBuf::from("synthetic/codex/session.jsonl");
        let mut parser = crate::parser::SessionParser::new(path.clone(), false);
        parser
            .apply_line(r#"{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{"id":"deadlock-test","timestamp":"2026-01-01T00:00:00Z"}}"#)
            .unwrap();
        let session = parser.session.unwrap();
        let storage_id = session.effective_storage_id();
        state.publish_watched_session(&path, session.clone());

        let stop = Arc::new(AtomicBool::new(false));
        let reader_state = Arc::clone(&state);
        let reader_stop = Arc::clone(&stop);
        let reader_id = storage_id.clone();
        let reader = std::thread::spawn(move || {
            for _ in 0..2000 {
                if reader_stop.load(Ordering::Relaxed) {
                    break;
                }
                let _ = reader_state.registered_transcript_source(&reader_id);
            }
        });
        for _ in 0..2000 {
            state.publish_watched_session(&path, session.clone());
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    }
}
