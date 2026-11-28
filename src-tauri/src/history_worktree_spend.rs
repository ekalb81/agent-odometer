//! A project-scoped allocation of verified ledger facts. The archive's
//! recorded worktree runs supply labels only; amounts come from the ledger.
use super::*;
use crate::model::ClaudeWorktreeHistory;
use crate::query::{price_buckets_detailed_controlled, PricedSurface, RateTable};
use crate::rates::RateCard;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorktreeSpendGrouping {
    #[default]
    BranchAndDirectory,
    Branch,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
enum BranchEvidence {
    Recorded,
    BeforeFirstBranch,
    BranchUnavailable,
    HistoryNotCaptured,
    ProviderUnsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
struct WorktreeGroup {
    harness: String,
    evidence: Option<BranchEvidence>,
    branch: Option<String>,
    cwd: Option<String>,
}

#[derive(Debug, Serialize)]
struct WorktreeSpendCost {
    amount: Option<f64>,
    currency: String,
    partial: bool,
    estimated: bool,
}

#[derive(Debug, Serialize)]
struct WorktreeSpendAmounts {
    tokens: TokenTotals,
    sessions: usize,
    plan: Option<WorktreeSpendCost>,
    api: Option<WorktreeSpendCost>,
}

#[derive(Debug, Serialize)]
struct WorktreeSpendRow {
    #[serde(flatten)]
    group: WorktreeGroup,
    #[serde(flatten)]
    amounts: WorktreeSpendAmounts,
}

#[derive(Debug, Serialize)]
struct WorktreeSpendTotal {
    harness: String,
    #[serde(flatten)]
    amounts: WorktreeSpendAmounts,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProjectWorktreeSpend {
    rows: Vec<WorktreeSpendRow>,
    totals: Vec<WorktreeSpendTotal>,
    sessions: usize,
    retained_sessions: usize,
}

#[derive(Default)]
struct Spend {
    tokens: TokenTotals,
    sessions: usize,
    buckets: BTreeMap<(String, Option<String>), TokenTotals>,
    has_unmodeled_usage: bool,
}

impl Spend {
    fn record(&mut self, model: &str, tier: Option<&str>, tokens: &TokenTotals) {
        self.tokens += tokens;
        if model.is_empty() {
            self.has_unmodeled_usage = true;
        } else {
            *self
                .buckets
                .entry((model.to_owned(), tier.map(str::to_owned)))
                .or_default() += tokens;
        }
    }

    fn price(
        self,
        rates: &RateCard,
        harness: &str,
        now: DateTime<Utc>,
        control: &QueryControl,
    ) -> Result<WorktreeSpendAmounts> {
        let buckets: Vec<_> = self
            .buckets
            .into_iter()
            .map(|((model, service_tier), tokens)| TierBucket {
                model,
                service_tier,
                tokens,
            })
            .collect();
        let price = |table, currency: &str| -> Result<Option<WorktreeSpendCost>> {
            Ok(
                price_buckets_detailed_controlled(rates, harness, &buckets, table, now, || {
                    control.check()
                })?
                .map(|surface| display_cost(surface, currency, self.has_unmodeled_usage)),
            )
        };
        let currency = rates.currencies.get(harness).unwrap_or(&rates.currency);
        Ok(WorktreeSpendAmounts {
            tokens: self.tokens,
            sessions: self.sessions,
            plan: price(RateTable::Plan, currency)?,
            api: price(RateTable::Api, "USD")?,
        })
    }
}

fn display_cost(
    surface: PricedSurface,
    currency: &str,
    has_unmodeled_usage: bool,
) -> WorktreeSpendCost {
    let amount = surface
        .by_model
        .iter()
        .any(|model| !model.unpriced)
        .then_some(surface.total);
    let partial = has_unmodeled_usage
        || !surface.unpriced_models.is_empty()
        || surface.missing_models.iter().any(|missing| {
            !surface
                .by_model
                .iter()
                .any(|model| &model.model == missing && !model.unpriced)
        });
    let estimated = surface.by_model.iter().any(|model| {
        matches!(
            model.basis,
            crate::rates::PricingBasis::Fallback | crate::rates::PricingBasis::Estimated
        )
    });
    WorktreeSpendCost {
        amount,
        currency: currency.into(),
        partial,
        estimated,
    }
}

fn worktree_group(
    harness: &str,
    is_claude: bool,
    history: Option<&ClaudeWorktreeHistory>,
    index: usize,
    grouping: WorktreeSpendGrouping,
) -> WorktreeGroup {
    let history = history.filter(|history| index < history.observed_events);
    let context = history.and_then(|history| history.at(index));
    let branch = context.and_then(|context| context.branch.clone());
    let evidence = match history {
        Some(_) if branch.is_some() => BranchEvidence::Recorded,
        Some(history) if history.first_branch_at.is_some_and(|first| index < first) => {
            BranchEvidence::BeforeFirstBranch
        }
        Some(_) => BranchEvidence::BranchUnavailable,
        None if is_claude => BranchEvidence::HistoryNotCaptured,
        None => BranchEvidence::ProviderUnsupported,
    };
    WorktreeGroup {
        harness: harness.to_owned(),
        evidence: (grouping != WorktreeSpendGrouping::Directory).then_some(evidence),
        branch: branch.filter(|_| grouping != WorktreeSpendGrouping::Directory),
        cwd: context
            .and_then(|context| context.cwd.clone())
            .filter(|_| grouping != WorktreeSpendGrouping::Branch),
    }
}

impl HistoryStore {
    pub(crate) fn project_worktree_spend(
        &self,
        keys: &[String],
        bounds: RangeWindow,
        grouping: WorktreeSpendGrouping,
        rates: &RateCard,
        now: DateTime<Utc>,
    ) -> Result<ProjectWorktreeSpend> {
        if matches!(bounds, (Some(from), Some(to)) if from > to) {
            bail!("query end precedes start");
        }
        let (connection, control) = self.accounting_reader()?;
        self.prove_accounting_on(&connection, keys, &[bounds], &control)?;
        let from = bounds.0.map_or(i64::MIN, |value| value.timestamp_millis());
        let to = bounds.1.map_or(i64::MAX, |value| value.timestamp_millis());
        let mut facts = connection.prepare(
            "SELECT event_index, model, service_tier, input_tokens, cached_input_tokens,
                    cache_creation_input_tokens, output_tokens, reasoning_output_tokens, total_tokens,
                    cache_creation_5m_input_tokens, cache_creation_1h_input_tokens
             FROM durable_token_events
             WHERE session_key = ?1 AND timestamp_ms BETWEEN ?2 AND ?3",
        )?;
        let mut provenance = connection.prepare(
            "SELECT d.lifecycle <> 'present',
                    CASE WHEN ?2 AND length(s.session_json) <= 67108864
                         THEN json_extract(s.session_json, '$.claude_worktree_history') END
             FROM durable_sessions d LEFT JOIN session_snapshots s
               ON s.session_key = d.session_key AND s.version = d.current_snapshot_version
             WHERE d.session_key = ?1",
        )?;
        let mut groups = BTreeMap::<WorktreeGroup, Spend>::new();
        let mut totals = BTreeMap::<String, Spend>::new();
        let mut sessions = 0;
        let mut retained_sessions = 0;
        let claude = claude_code_provider_id();
        for key in keys {
            control.check()?;
            let mut events = facts.query(params![key, from, to])?;
            let Some(mut row) = events.next()? else {
                continue;
            };
            let harness = key.split_once(':').map_or("unknown", |(prefix, _)| prefix);
            let is_claude = harness == claude.as_str();
            let (retained, raw): (bool, Option<String>) = provenance
                .query_row(params![key, is_claude], |value| {
                    Ok((value.get(0)?, value.get(1)?))
                })?;
            let attribution = match raw {
                Some(raw) => {
                    control.consume_snapshot_bytes(raw.len())?;
                    Some(serde_json::from_str::<ClaudeWorktreeHistory>(&raw)?)
                }
                None => None,
            };
            let mut seen = HashSet::new();
            let total = totals.entry(harness.to_owned()).or_default();
            loop {
                control.consume_row()?;
                let index = usize::try_from(row.get::<_, i64>(0)?)?;
                let model: Option<String> = row.get(1)?;
                let tier: Option<String> = row.get(2)?;
                let token_count =
                    |column| -> Result<u64> { Ok(u64::try_from(row.get::<_, i64>(column)?)?) };
                let tokens = TokenTotals {
                    input_tokens: token_count(3)?,
                    cached_input_tokens: token_count(4)?,
                    cache_creation_input_tokens: token_count(5)?,
                    output_tokens: token_count(6)?,
                    reasoning_output_tokens: token_count(7)?,
                    total_tokens: token_count(8)?,
                    cache_creation_5m_input_tokens: token_count(9)?,
                    cache_creation_1h_input_tokens: token_count(10)?,
                };
                let group =
                    worktree_group(harness, is_claude, attribution.as_ref(), index, grouping);
                let first_in_group = seen.insert(group.clone());
                let spend = groups.entry(group).or_default();
                spend.record(
                    model.as_deref().unwrap_or_default(),
                    tier.as_deref(),
                    &tokens,
                );
                spend.sessions += usize::from(first_in_group);
                total.record(
                    model.as_deref().unwrap_or_default(),
                    tier.as_deref(),
                    &tokens,
                );
                let Some(next) = events.next()? else { break };
                row = next;
            }
            total.sessions += 1;
            sessions += 1;
            retained_sessions += usize::from(retained);
        }
        let rows = groups
            .into_iter()
            .map(|(group, spend)| {
                let amounts = spend.price(rates, &group.harness, now, &control)?;
                Ok(WorktreeSpendRow { group, amounts })
            })
            .collect::<Result<Vec<_>>>()?;
        let totals = totals
            .into_iter()
            .map(|(harness, spend)| {
                let amounts = spend.price(rates, &harness, now, &control)?;
                Ok(WorktreeSpendTotal { harness, amounts })
            })
            .collect::<Result<Vec<_>>>()?;
        let report = ProjectWorktreeSpend {
            rows,
            totals,
            sessions,
            retained_sessions,
        };
        if serde_json::to_vec(&report)?.len() > control.max_output_bytes() {
            bail!(
                "branch spend result exceeds the output limit; narrow the date or session filters"
            );
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_parser::ClaudeSessionParser;
    use crate::model::storage_id_for_session;
    use crate::query::price_range_totals;
    use serde_json::{json, Value};

    fn call(timestamp: &str, id: &str, input: u64) -> Value {
        json!({
            "type": "assistant", "timestamp": timestamp, "sessionId": "synthetic-claude",
            "message": {
                "id": id, "model": "claude-sonnet-4-6",
                "usage": { "input_tokens": input, "output_tokens": 2,
                    "cache_creation_input_tokens": 5, "cache_read_input_tokens": 10,
                    "cache_creation": { "ephemeral_5m_input_tokens": 2, "ephemeral_1h_input_tokens": 3 } }
            }
        })
    }

    #[test]
    fn worktree_spend_reconciles_switches_and_retained_coverage_to_the_ledger() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("synthetic.jsonl");
        let mut parser = ClaudeSessionParser::new(path.clone());
        let mut before = call("2026-07-21T03:05:00Z", "before", 10);
        before["cwd"] = json!("/synthetic/repo");
        let main = call("2026-07-21T03:15:00Z", "main", 20);
        let mut feature = call("2026-07-21T04:00:00Z", "feature", 30);
        feature["cwd"] = json!("/synthetic/feature");
        feature["gitBranch"] = json!("work/feature");
        let mut unknown = call("2026-07-21T05:15:00Z", "unknown", 50);
        unknown["cwd"] = json!("/synthetic/other");
        for line in [
            before,
            json!({"type":"user","timestamp":"2026-07-21T03:10:00Z",
                "sessionId":"synthetic-claude","uuid":"turn","gitBranch":"main",
                "cwd":"/synthetic/repo","message":{"content":"Work on this example."}}),
            main.clone(),
            main,
            feature,
            call("2026-07-21T05:00:00Z", "carry", 40),
            unknown,
        ] {
            parser.apply_line(&line.to_string()).unwrap();
        }
        let session = parser.session.unwrap();
        let history = HistoryStore::open(&temp.path().join("history.db")).unwrap();
        let generation = history.begin_scan().unwrap();
        let recorded = history.observe(&path, &session, generation).unwrap();
        history.mark_path_missing(&path).unwrap();

        let mut legacy = session.clone();
        legacy.id = "synthetic-legacy".into();
        legacy.storage_id = storage_id_for_session(&legacy.harness, &legacy.id);
        legacy.claude_worktree_history = None;
        let legacy_path = temp.path().join("legacy.jsonl");
        let retained = history.observe(&legacy_path, &legacy, generation).unwrap();
        history.mark_path_missing(&legacy_path).unwrap();

        let mut codex = legacy;
        codex.harness = codex_provider_id();
        codex.id = "synthetic-codex".into();
        codex.storage_id = storage_id_for_session(&codex.harness, &codex.id);
        for point in &mut codex.tokens_history {
            point.model = Some("gpt-5.5".into());
        }
        let codex = history
            .observe(&temp.path().join("codex.jsonl"), &codex, generation)
            .unwrap();
        let keys = [
            recorded.session.storage_id,
            retained.session.storage_id,
            codex.session.storage_id,
        ];
        let from = "2026-07-21T03:04:00Z".parse().unwrap();
        let to = "2026-07-21T05:15:00Z".parse().unwrap();
        let bounds = (Some(from), Some(to));
        let rates: RateCard = serde_json::from_str(include_str!("../rates.json")).unwrap();
        let report = history
            .project_worktree_spend(&keys, bounds, WorktreeSpendGrouping::default(), &rates, to)
            .unwrap();
        let ledger = history.range_totals_multi(&keys, &[bounds]).unwrap();
        assert_eq!(report.sessions, 3);
        let claude = report
            .totals
            .iter()
            .find(|t| t.harness == "claude_code")
            .unwrap();
        assert_eq!(claude.amounts.tokens.cache_creation_5m_input_tokens, 20);
        assert_eq!(claude.amounts.tokens.cache_creation_1h_input_tokens, 30);
        assert_eq!(report.retained_sessions, 2);
        assert_eq!(report.rows.len(), 6);
        let row = |evidence, branch| {
            report
                .rows
                .iter()
                .find(|row| {
                    row.group.evidence == Some(evidence) && row.group.branch.as_deref() == branch
                })
                .unwrap()
        };
        assert_eq!(
            row(BranchEvidence::BeforeFirstBranch, None)
                .amounts
                .tokens
                .total_tokens,
            27
        );
        assert_eq!(
            row(BranchEvidence::Recorded, Some("main"))
                .amounts
                .tokens
                .total_tokens,
            37
        );
        assert_eq!(
            row(BranchEvidence::Recorded, Some("work/feature"))
                .amounts
                .tokens
                .total_tokens,
            104
        );
        assert_eq!(
            row(BranchEvidence::BranchUnavailable, None)
                .group
                .cwd
                .as_deref(),
            Some("/synthetic/other")
        );
        assert_eq!(
            row(BranchEvidence::HistoryNotCaptured, None)
                .amounts
                .sessions,
            1
        );
        assert_eq!(
            row(BranchEvidence::ProviderUnsupported, None)
                .amounts
                .api
                .as_ref()
                .unwrap()
                .currency,
            "USD"
        );
        for total in &report.totals {
            let mut tokens = TokenTotals::default();
            let mut plan = 0.0;
            let mut api = 0.0;
            for id in keys
                .iter()
                .filter(|id| id.split_once(':').unwrap().0 == total.harness)
            {
                let range = &ledger[0][id];
                tokens += &range.tokens;
                plan += price_range_totals(&rates, &total.harness, range, RateTable::Plan, to)
                    .0
                    .unwrap();
                api += price_range_totals(&rates, &total.harness, range, RateTable::Api, to)
                    .0
                    .unwrap_or_default();
            }
            assert_eq!(total.amounts.tokens, tokens);
            assert!((total.amounts.plan.as_ref().unwrap().amount.unwrap() - plan).abs() < 1e-10);
            let sum: f64 = report
                .rows
                .iter()
                .filter(|row| row.group.harness == total.harness)
                .map(|row| row.amounts.plan.as_ref().unwrap().amount.unwrap())
                .sum();
            assert!((sum - plan).abs() < 1e-10);
            if let Some(surface) = &total.amounts.api {
                assert!((surface.amount.unwrap() - api).abs() < 1e-10);
                assert_ne!(
                    total.amounts.plan.as_ref().unwrap().currency,
                    surface.currency
                );
            }
        }

        let carried = history
            .project_worktree_spend(
                &keys[..1],
                (
                    Some("2026-07-21T05:00:00Z".parse().unwrap()),
                    Some("2026-07-21T05:00:00Z".parse().unwrap()),
                ),
                WorktreeSpendGrouping::default(),
                &rates,
                to,
            )
            .unwrap();
        assert_eq!(carried.rows.len(), 1);
        assert_eq!(
            carried.rows[0].group.branch.as_deref(),
            Some("work/feature")
        );
        assert_eq!(
            carried.rows[0].group.cwd.as_deref(),
            Some("/synthetic/feature")
        );
        assert_eq!(carried.rows[0].amounts.tokens.total_tokens, 57);

        let directories = history
            .project_worktree_spend(
                &keys[..1],
                bounds,
                WorktreeSpendGrouping::Directory,
                &rates,
                to,
            )
            .unwrap();
        let repo = directories
            .rows
            .iter()
            .find(|row| row.group.cwd.as_deref() == Some("/synthetic/repo"))
            .unwrap();
        assert_eq!(repo.amounts.tokens.total_tokens, 64);
        assert_eq!(repo.amounts.sessions, 1);
        assert_eq!(directories.sessions, 1);
        let branches = history
            .project_worktree_spend(
                &keys[..1],
                bounds,
                WorktreeSpendGrouping::Branch,
                &rates,
                to,
            )
            .unwrap();
        assert!(branches.rows.iter().all(|row| row.group.cwd.is_none()));
        assert_eq!(
            branches.totals[0].amounts.tokens,
            directories.totals[0].amounts.tokens
        );
    }
}
