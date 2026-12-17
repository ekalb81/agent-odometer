use odometer_lib::model::Harness;
use odometer_lib::provider::{
    antigravity_provider_id, claude_code_provider_id, codex_provider_id, gemini_cli_provider_id,
    IncrementalProviderParser, ProviderAdapter, ProviderId, ProviderRegistry, ProviderSource,
    ProviderSourceKind, ProviderSourceSet,
};
use odometer_lib::scanner;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone)]
struct ProviderCase {
    id: &'static str,
    fixture: &'static str,
    expected_session_id: &'static str,
    harness: Harness,
}

/// Generated from the live registry rather than hand-listed (issue #40 entry
/// condition): every adapter `ProviderRegistry::builtin()` returns must have
/// a matching arm here with its own synthetic fixture and expected session
/// id, or this panics immediately instead of letting the contract suite
/// quietly cover fewer providers than are actually registered.
fn cases() -> Vec<ProviderCase> {
    ProviderRegistry::builtin()
        .adapters()
        .map(|adapter| {
            let descriptor = adapter.descriptor();
            let id = descriptor.id.as_str();
            match id {
                "codex" => ProviderCase {
                    id: "codex",
                    fixture: "sample-session.jsonl",
                    expected_session_id: "019e2ba6-95be-7bd2-a255-238cdf02936c",
                    harness: codex_provider_id(),
                },
                "claude_code" => ProviderCase {
                    id: "claude_code",
                    fixture: "claude-session.jsonl",
                    expected_session_id: "11111111-2222-3333-4444-555555555555",
                    harness: claude_code_provider_id(),
                },
                "gemini_cli" => ProviderCase {
                    id: "gemini_cli",
                    // Mirrors the real on-disk layout
                    // (`~/.gemini/tmp/<project-hash>/chats/session-*.jsonl`)
                    // since `accepts_path` requires a `chats` parent
                    // directory and a `session-` filename prefix.
                    fixture: "gemini/chats/session-1.jsonl",
                    expected_session_id: "77777777-8888-9999-aaaa-bbbbbbbbbbbb",
                    harness: gemini_cli_provider_id(),
                },
                "antigravity" => ProviderCase {
                    id: "antigravity",
                    fixture: "antigravity-cli/brain/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/.system_generated/logs/transcript_full.jsonl",
                    expected_session_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                    harness: antigravity_provider_id(),
                },
                other => panic!(
                    "provider '{other}' is registered in ProviderRegistry::builtin() but has no \
                     contract-test case in provider_contract_tests.rs::cases(); add a synthetic \
                     fixture and a matching arm before enabling this provider"
                ),
            }
        })
        .collect()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn adapter(id: &str) -> &'static dyn ProviderAdapter {
    let id = ProviderId::new(id).unwrap();
    ProviderRegistry::builtin().adapter(&id).unwrap()
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn registry_has_unique_stable_ids_and_unknowns_fail_closed() {
    assert_send_sync::<ProviderRegistry>();
    assert_send_sync::<ProviderSourceSet>();
    assert_send_sync::<Box<dyn IncrementalProviderParser>>();

    let registry = ProviderRegistry::builtin();
    let descriptors: Vec<_> = registry.descriptors().collect();
    let ids: Vec<_> = descriptors
        .iter()
        .map(|descriptor| descriptor.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["codex", "claude_code", "gemini_cli", "antigravity"]
    );
    assert_eq!(ids.iter().copied().collect::<HashSet<_>>().len(), ids.len());
    assert_eq!(registry.adapters().len(), descriptors.len());
    // Every registered adapter must have a matching contract case (issue #40
    // entry condition): a provider added to the registry without a fixture
    // here would otherwise silently ship uncovered.
    assert_eq!(cases().len(), registry.adapters().len());
    assert!(descriptors[0].capabilities.archived_sources);
    assert!(descriptors[0].capabilities.session_index);
    assert_eq!(descriptors[0].capabilities.currency, "credits");
    assert!(descriptors[0].capabilities.deep_link);
    assert!(descriptors[0].capabilities.quota_source);
    assert!(!descriptors[1].capabilities.archived_sources);
    assert!(!descriptors[1].capabilities.session_index);
    assert_eq!(descriptors[1].capabilities.currency, "USD");
    assert!(!descriptors[1].capabilities.deep_link);
    assert!(!descriptors[1].capabilities.quota_source);
    assert!(!descriptors[2].capabilities.archived_sources);
    assert!(!descriptors[2].capabilities.session_index);
    assert_eq!(descriptors[2].capabilities.currency, "USD");
    assert!(!descriptors[2].capabilities.deep_link);
    assert!(!descriptors[2].capabilities.quota_source);

    let unknown = ProviderId::new("future_provider").unwrap();
    assert!(registry.adapter(&unknown).is_none());
    let error = ProviderSourceSet::try_new([ProviderSource::new(
        unknown,
        PathBuf::from("future-sessions"),
        ProviderSourceKind::Live,
    )])
    .unwrap_err()
    .to_string();
    assert!(error.contains("future_provider"));
    assert!(ProviderId::new("FutureProvider").is_err());
    assert!(ProviderId::new("").is_err());
}

#[test]
fn source_ownership_collapses_redundancy_and_rejects_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("sessions");
    let child = parent.join("nested");

    let collapsed = ProviderSourceSet::try_new([
        ProviderSource::new(codex_provider_id(), child.clone(), ProviderSourceKind::Live),
        ProviderSource::new(
            codex_provider_id(),
            parent.clone(),
            ProviderSourceKind::Live,
        ),
    ])
    .unwrap();
    assert_eq!(collapsed.len(), 1);
    assert_eq!(collapsed.iter().next().unwrap().root(), parent);
    assert_eq!(
        collapsed
            .resolve(&child.join("session.jsonl"))
            .unwrap()
            .root(),
        parent
    );

    let cross_provider = ProviderSourceSet::try_new([
        ProviderSource::new(
            codex_provider_id(),
            parent.clone(),
            ProviderSourceKind::Live,
        ),
        ProviderSource::new(
            claude_code_provider_id(),
            child.clone(),
            ProviderSourceKind::Live,
        ),
    ]);
    assert!(cross_provider
        .unwrap_err()
        .to_string()
        .contains("ambiguous ownership"));

    let cross_kind = ProviderSourceSet::try_new([
        ProviderSource::new(
            codex_provider_id(),
            parent.clone(),
            ProviderSourceKind::Live,
        ),
        ProviderSource::new(codex_provider_id(), child, ProviderSourceKind::Archived),
    ]);
    assert!(cross_kind
        .unwrap_err()
        .to_string()
        .contains("ambiguous ownership"));

    let unsupported_archive = ProviderSourceSet::try_new([ProviderSource::new(
        claude_code_provider_id(),
        dir.path().join("claude-archive"),
        ProviderSourceKind::Archived,
    )]);
    assert!(unsupported_archive
        .unwrap_err()
        .to_string()
        .contains("does not support archived sources"));
}

#[cfg(windows)]
#[test]
fn source_resolution_matches_verbatim_unc_watcher_paths() {
    let root = PathBuf::from(r"\\server\share\sessions");
    let sources = ProviderSourceSet::try_new([ProviderSource::new(
        codex_provider_id(),
        root.clone(),
        ProviderSourceKind::Live,
    )])
    .unwrap();

    let resolved = sources
        .resolve(Path::new(r"\\?\UNC\server\share\sessions\thread.jsonl"))
        .expect("verbatim UNC watcher path should match the configured UNC root");
    assert_eq!(resolved.root(), root);
}

#[test]
fn every_builtin_provider_passes_full_incremental_and_truncation_contracts() {
    for case in cases() {
        let adapter = adapter(case.id);
        let source_path = fixture(case.fixture);
        assert!(adapter.accepts_path(&source_path));
        assert!(!adapter.accepts_path(Path::new("session.txt")));

        let full = adapter
            .parse_file(&source_path, ProviderSourceKind::Live)
            .unwrap()
            .unwrap();
        assert_eq!(full.id, case.expected_session_id);
        assert_eq!(full.harness, case.harness);
        assert!(!full.archived);
        assert_eq!(
            adapter.accepts_cached_session(&full, ProviderSourceKind::Live),
            adapter.uses_scan_cache()
        );

        let bytes = std::fs::read(&source_path).unwrap();
        let line_ends: Vec<_> = bytes
            .iter()
            .enumerate()
            .filter_map(|(index, byte)| (*byte == b'\n').then_some(index))
            .collect();
        assert!(line_ends.len() >= 3);
        let complete_end = line_ends[1] + 1;
        let third_end = line_ends[2];
        let partial_end = complete_end + (third_end - complete_end) / 2;
        assert!(partial_end > complete_end);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(case.fixture);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &bytes[..partial_end]).unwrap();
        let mut incremental = adapter
            .incremental_parser(path.clone(), ProviderSourceKind::Live)
            .unwrap();
        assert!(incremental.parse_to_end().unwrap());
        let partial = incremental.session().unwrap();
        assert!(partial.tokens_history.is_empty());

        std::fs::write(&path, &bytes).unwrap();
        assert!(incremental.parse_to_end().unwrap());
        let parsed = incremental.session().unwrap();
        assert_eq!(parsed.harness, full.harness);
        assert_eq!(parsed.tokens_total, full.tokens_total);
        assert_eq!(parsed.tokens_by_model, full.tokens_by_model);
        assert_eq!(parsed.tokens_history, full.tokens_history);
        assert_eq!(parsed.total_turns, full.total_turns);
        assert_eq!(parsed.tool_observations, full.tool_observations);

        std::fs::write(&path, &bytes[..complete_end]).unwrap();
        assert!(incremental.parse_to_end().unwrap());
        let truncated = incremental.session().unwrap();
        assert_eq!(truncated.harness, case.harness);
        assert_eq!(truncated.tokens_total.total_tokens, 0);
        assert!(truncated.tokens_history.is_empty());
        assert!(truncated.tool_observations.is_empty());
    }
}

#[test]
fn archived_source_behavior_stays_provider_specific() {
    let codex = adapter("codex");
    let archived = codex
        .parse_file(
            &fixture("sample-session.jsonl"),
            ProviderSourceKind::Archived,
        )
        .unwrap()
        .unwrap();
    assert!(archived.archived);
    assert!(codex.accepts_cached_session(&archived, ProviderSourceKind::Archived));
    assert!(!codex.accepts_cached_session(&archived, ProviderSourceKind::Live));

    let claude = adapter("claude_code");
    assert!(claude
        .parse_file(
            &fixture("claude-session.jsonl"),
            ProviderSourceKind::Archived
        )
        .is_err());
}

#[test]
fn antigravity_reads_both_clients_and_prices_only_recorded_generations() {
    use odometer_lib::{
        history_store::HistoryStore, query::price_session_details, rates::RateCard,
    };
    use rusqlite::{params, Connection};

    let case = cases()
        .into_iter()
        .find(|case| case.id == "antigravity")
        .unwrap();
    let fixture = fixture(case.fixture);
    let relative = case.fixture.strip_prefix("antigravity-cli/").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let adapter = adapter(case.id);
    let rates = RateCard::load_bundled().unwrap();
    let ledger = HistoryStore::open(&dir.path().join("odometer.sqlite")).unwrap();

    for (root_name, client) in [("antigravity-cli", "CLI"), ("antigravity", "Desktop")] {
        let root = dir.path().join(root_name);
        let transcript = root.join(relative);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::copy(&fixture, &transcript).unwrap();
        let compact = transcript.with_file_name("transcript.jsonl");
        std::fs::copy(&fixture, &compact).unwrap();
        assert!(!adapter.accepts_path(&compact));
        let db_dir = root.join("conversations");
        std::fs::create_dir(&db_dir).unwrap();
        let db_path = db_dir.join(format!("{}.db", case.expected_session_id));
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "PRAGMA user_version = 1; PRAGMA journal_mode = WAL;
            CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        // Generation 1 has 10 uncached + 30 cached + 5 cache-written input,
        // and 7 output including 4 reasoning. Generation 2 is from the
        // older format where the transcript itself omitted model and usage.
        let first: &[u8] = &[
            0x0a, 12, 0x22, 10, 0x10, 10, 0x18, 7, 0x20, 5, 0x28, 30, 0x48, 4, 0x12, 1, 2,
        ];
        let second: &[u8] = &[0x0a, 8, 0x22, 6, 0x10, 12, 0x18, 5, 0x48, 2, 0x12, 1, 3];
        connection
            .execute(
                "INSERT INTO gen_metadata VALUES (1, ?1), (2, ?2)",
                params![first, second],
            )
            .unwrap();

        let wal = db_dir.join(format!("{}.db-wal", case.expected_session_id));
        assert_eq!(
            adapter.transcript_for_companion(&wal).as_deref(),
            Some(transcript.as_path())
        );
        let session = adapter
            .parse_file(&transcript, ProviderSourceKind::Live)
            .unwrap()
            .unwrap();
        assert_eq!(session.originator.as_deref(), Some(client));
        assert_eq!(
            session.first_user_message.as_deref(),
            Some("List the fixture files.")
        );
        assert_eq!(session.total_turns, 1);
        assert_eq!(session.tokens_history.len(), 2);
        assert_eq!(session.tokens_total.input_tokens, 57);
        assert_eq!(session.tokens_total.cached_input_tokens, 30);
        assert_eq!(session.tokens_total.cache_creation_input_tokens, 5);
        assert_eq!(session.tokens_total.output_tokens, 12);
        assert_eq!(session.tokens_total.reasoning_output_tokens, 6);
        assert_eq!(session.tokens_total.total_tokens, 69);
        assert_eq!(session.turns[0].tokens, session.tokens_total);
        assert_eq!(session.tool_metrics.calls, 1);

        let detail = price_session_details(session.clone(), &rates, session.last_event_at);
        assert_eq!(detail.pricing.plan.unpriced_models, ["Unreported model"]);
        assert!(
            detail.pricing.turn_prices[&session.turns[0].turn_id]
                .plan
                .unpriced
        );
        assert!(
            (detail.pricing.plan.total - (15.0 * 3.0 + 30.0 * 0.15 + 7.0 * 15.0) / 1_000_000.0)
                .abs()
                < 1e-12
        );

        let key = ledger.observe(&transcript, &session, 1).unwrap().key;
        let from = "2026-11-27T12:35:00Z".parse().unwrap();
        let to = "2026-11-27T14:30:00Z".parse().unwrap();
        let range = [(Some(from), Some(to))];
        let durable = ledger
            .range_totals_multi(std::slice::from_ref(&key), &range)
            .unwrap();
        assert_eq!(
            durable[0][&key].tokens,
            session.range_totals(Some(from), Some(to)).tokens
        );
        assert_eq!(
            durable[0][&key].buckets,
            session.range_totals(Some(from), Some(to)).buckets
        );

        // After the provider closes, opening the checkpointed DB yields the same facts.
        drop(connection);
        let closed = adapter
            .parse_file(&transcript, ProviderSourceKind::Live)
            .unwrap()
            .unwrap();
        assert_eq!(closed.tokens_history, session.tokens_history);
    }
    assert_eq!(
        ledger.session_count().unwrap(),
        1,
        "mirrored data shares one ledger session"
    );
}

#[test]
fn mixed_provider_scan_uses_adapters_and_keeps_progress_monotonic() {
    let dir = tempfile::tempdir().unwrap();
    let codex_root = dir.path().join("codex");
    let claude_root = dir.path().join("claude");
    std::fs::create_dir_all(&codex_root).unwrap();
    std::fs::create_dir_all(&claude_root).unwrap();
    std::fs::copy(
        fixture("sample-session.jsonl"),
        codex_root.join("codex-session.jsonl"),
    )
    .unwrap();
    std::fs::copy(
        fixture("claude-session.jsonl"),
        claude_root.join("claude-session.jsonl"),
    )
    .unwrap();
    std::fs::write(codex_root.join("ignored.txt"), "not a transcript").unwrap();

    let sources = ProviderSourceSet::try_new([
        ProviderSource::new(codex_provider_id(), codex_root, ProviderSourceKind::Live),
        ProviderSource::new(
            claude_code_provider_id(),
            claude_root,
            ProviderSourceKind::Live,
        ),
    ])
    .unwrap();
    let sessions = Mutex::new(Vec::new());
    let progress = Mutex::new(Vec::new());
    let report = scanner::scan_all(
        &sources,
        None,
        |batch| {
            let mut sessions = sessions.lock().unwrap();
            for (_path, session) in batch {
                sessions.push((session.harness.clone(), session.id.clone()));
            }
        },
        |done, total| progress.lock().unwrap().push((done, total)),
    );

    let mut sessions = sessions.into_inner().unwrap();
    sessions.sort_by(|left, right| left.1.cmp(&right.1));
    assert_eq!(sessions.len(), 2);
    assert!(sessions
        .iter()
        .any(|session| session.0 == codex_provider_id()));
    assert!(sessions
        .iter()
        .any(|session| session.0 == claude_code_provider_id()));
    assert_eq!(report.files, 2);
    assert_eq!(report.parsed_files, 2);
    assert_eq!(report.parse_failures, 0);

    // Per-provider breakdown (issue #39 diagnostics) must attribute each
    // discovered/parsed file to its owning provider, not just the aggregate.
    assert_eq!(report.per_provider.len(), 2);
    let codex_counts = &report.per_provider[&codex_provider_id()];
    assert_eq!(codex_counts.discovered, 1);
    assert_eq!(codex_counts.parsed, 1);
    assert_eq!(codex_counts.parse_failures, 0);
    let claude_counts = &report.per_provider[&claude_code_provider_id()];
    assert_eq!(claude_counts.discovered, 1);
    assert_eq!(claude_counts.parsed, 1);
    assert_eq!(claude_counts.parse_failures, 0);

    let progress = progress.into_inner().unwrap();
    assert_eq!(progress.first(), Some(&(0, 2)));
    assert_eq!(progress.last(), Some(&(2, 2)));
    assert!(progress
        .windows(2)
        .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1));
}
