use crate::model::{
    CategoryMetric, Harness, OptimizationFinding, TaskCategory, TokenTotals, ToolDimensionMetrics,
    ToolKind, ToolMetrics, ToolObservation, ToolOrigin, ToolOutcome, TurnClassification,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

pub const CLASSIFIER_VERSION: u32 = 1;
pub const ANALYZER_VERSION: u32 = 3;
pub const REPEATED_READ_THRESHOLD: usize = 3;
pub const CORRECTIVE_MUTATION_THRESHOLD: usize = 2;
pub const REPEATED_FAILURE_THRESHOLD: usize = 2;
pub const HIGH_TOOL_CHURN_THRESHOLD: usize = 40;
pub const EXCESSIVE_OUTPUT_BYTES_THRESHOLD: u64 = 1024 * 1024;

pub fn classify_tool(name: &str) -> ToolKind {
    let value = name.to_ascii_lowercase();
    if value == "glob" {
        return ToolKind::Search;
    }
    if value == "ls" {
        return ToolKind::Read;
    }
    if [
        "edit", "write", "patch", "create", "delete", "remove", "rename", "move", "replace",
    ]
    .iter()
    .any(|part| value.contains(part))
    {
        ToolKind::Mutation
    } else if [
        "shell",
        "exec",
        "command",
        "bash",
        "powershell",
        "terminal",
        "cmd",
    ]
    .iter()
    .any(|part| value.contains(part))
    {
        ToolKind::Command
    } else if ["search", "find", "grep", "query"]
        .iter()
        .any(|part| value.contains(part))
    {
        ToolKind::Search
    } else if ["read", "get", "open", "view"]
        .iter()
        .any(|part| value.contains(part))
    {
        ToolKind::Read
    } else {
        ToolKind::Other
    }
}

fn stable_hash(value: &str) -> String {
    // FNV-1a is intentionally simple and stable across processes. This is an
    // identity key, not a security primitive; raw arguments are never stored.
    format!("{:016x}", crate::stable_hash::fnv1a64(value.as_bytes()))
}

fn resource_candidate(arguments: &Value) -> Option<&str> {
    [
        "path",
        "file_path",
        "target",
        "workdir",
        "cwd",
        "uri",
        "ref_id",
        "document_id",
        "spreadsheet_id",
        "command",
        "query",
    ]
    .iter()
    .find_map(|key| arguments.get(*key))
    .and_then(|value| value.as_str())
    .or_else(|| arguments.as_str())
    .filter(|candidate| !candidate.is_empty())
}

pub fn normalized_resource(arguments: &Value) -> Option<String> {
    resource_candidate(arguments).map(stable_hash)
}

pub fn normalized_target(name: &str, arguments: &Value) -> Option<String> {
    let kind = classify_tool(name);
    let resource = normalized_resource(arguments)?;
    let identity = if matches!(kind, ToolKind::Read | ToolKind::Search) {
        // A read's line/page/range selectors are part of the request identity.
        // The separate resource_id still lets a mutation invalidate every read
        // of the underlying private resource.
        let request = serde_json::to_string(arguments).unwrap_or_default();
        stable_hash(&format!("{name}\0{request}"))
    } else {
        resource
    };
    Some(format!("{}:{identity}", kind.as_str()))
}

fn collect_mcp_providers(text: &str, providers: &mut Vec<String>) {
    let mut remaining = text;
    while let Some(start) = remaining.find("mcp__") {
        let candidate = &remaining[start + 5..];
        let Some(end) = candidate.find("__") else {
            break;
        };
        let provider = &candidate[..end];
        if !provider.is_empty()
            && provider.len() <= 64
            && provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            let provider = provider.to_ascii_lowercase();
            if !providers.contains(&provider) && providers.len() < 16 {
                providers.push(provider);
            }
        }
        remaining = &candidate[end + 2..];
    }
}

/// Add a bounded, normalized tool identifier without retaining arguments or
/// orchestration source.
fn push_tool_identifier(value: &str, tools: &mut Vec<String>) {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return;
    }
    let value = value.to_ascii_lowercase();
    if !tools.contains(&value) && tools.len() < 32 {
        tools.push(value);
    }
}

fn collect_orchestrated_tools(source: &str, tools: &mut Vec<String>) {
    let mut remaining = source;
    while let Some(start) = remaining.find("tools.") {
        let candidate = &remaining[start + 6..];
        let end = candidate
            .bytes()
            .position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')))
            .unwrap_or(candidate.len());
        push_tool_identifier(&candidate[..end], tools);
        remaining = &candidate[end..];
    }
}

/// Returns bounded effective tool identifiers only. For orchestration wrappers,
/// the nested tool names replace the generic wrapper name.
pub fn effective_tools(name: &str, arguments: &Value) -> Vec<String> {
    let mut tools = Vec::new();
    if let Some(source) = arguments
        .get("input")
        .and_then(Value::as_str)
        .or_else(|| arguments.as_str())
    {
        collect_orchestrated_tools(source, &mut tools);
    }
    if tools.is_empty() {
        push_tool_identifier(name, &mut tools);
    }
    tools
}

/// Returns bounded MCP server identifiers only. Raw orchestration source,
/// arguments, paths, and tool output are never retained.
pub fn tool_providers(name: &str, arguments: &Value) -> Vec<String> {
    let mut providers = Vec::new();
    collect_mcp_providers(name, &mut providers);
    if let Some(source) = arguments
        .get("input")
        .and_then(Value::as_str)
        .or_else(|| arguments.as_str())
    {
        collect_mcp_providers(source, &mut providers);
    }
    providers
}

/// Bounded allowlist of safe shell command "families" (issue #44). Only the
/// leading token of a command line is ever inspected — after peeling off at
/// most one layer of a known interpreter wrapper (`bash -lc "..."`,
/// `powershell -Command "..."`, etc.) — never the raw arguments. A command
/// whose leading token is not in this list is bucketed under the safe
/// `"other"` label rather than stored verbatim.
const SHELL_FAMILIES: &[&str] = &[
    "git",
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "cargo",
    "rustc",
    "python",
    "python3",
    "pip",
    "pip3",
    "node",
    "docker",
    "docker-compose",
    "make",
    "cmake",
    "go",
    "pytest",
    "ls",
    "cat",
    "grep",
    "find",
    "curl",
    "wget",
    "kubectl",
    "terraform",
    "dotnet",
    "mvn",
    "gradle",
    "ruby",
    "gem",
    "bundle",
    "brew",
    "apt",
    "apt-get",
    "systemctl",
    "ssh",
    "scp",
    "rsync",
    "tar",
    "zip",
    "unzip",
    "sed",
    "awk",
    "chmod",
    "chown",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "echo",
    "pwsh",
    "powershell",
    "cmd",
    "bash",
    "sh",
    "zsh",
    "psql",
    "mysql",
    "sqlite3",
    "gh",
    "az",
    "aws",
    "gcloud",
    "jq",
    "tsc",
    "eslint",
    "prettier",
    "vitest",
    "jest",
    "playwright",
    // Windows PowerShell cmdlets, matched case-insensitively like everything
    // else in this list.
    "get-content",
    "get-childitem",
    "set-location",
    "new-item",
    "remove-item",
    "copy-item",
    "move-item",
    "select-string",
    "where-object",
    "foreach-object",
    "write-output",
    "test-path",
    "join-path",
    "get-item",
    "invoke-webrequest",
    "invoke-restmethod",
];

/// Peels at most one layer of a known interpreter wrapper so the classified
/// family reflects the program actually being run, not the shell that
/// launched it (`bash -lc "npm test"` classifies as `npm`, not `bash`).
fn strip_shell_wrapper(command: &str) -> &str {
    let trimmed = command.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    const WRAPPERS: &[&str] = &[
        "bash -lc ",
        "bash -c ",
        "sh -lc ",
        "sh -c ",
        "zsh -lc ",
        "powershell -command ",
        "powershell.exe -command ",
        "pwsh -command ",
        "cmd /c ",
        "cmd.exe /c ",
    ];
    for wrapper in WRAPPERS {
        if lower.starts_with(wrapper) {
            return trimmed[wrapper.len()..]
                .trim()
                .trim_matches(|c| c == '"' || c == '\'');
        }
    }
    trimmed
}

/// Classifies a command line's safe shell family. Never retains the raw
/// command text: only a bounded allowlisted label, or the safe `"other"`
/// catch-all, is ever returned.
pub fn classify_shell_family(command: &str) -> Option<String> {
    let command = strip_shell_wrapper(command);
    // A leading token quoted with `"` or `'` (common for a Windows path
    // containing spaces, e.g. `"C:\Program Files\Git\bin\git.exe" status`)
    // is read up to its matching quote; an unquoted leading token with a
    // space in it (no shell would accept that unquoted) is not something
    // this can recover — its first whitespace-delimited piece still
    // classifies safely to `"other"` rather than guessing.
    let first = if let Some(rest) = command.strip_prefix('"') {
        rest.split('"').next()?
    } else if let Some(rest) = command.strip_prefix('\'') {
        rest.split('\'').next()?
    } else {
        command
            .split(|c: char| c.is_whitespace() || matches!(c, '&' | '|' | ';'))
            .find(|token| !token.is_empty())?
    };
    let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let lower = base.to_ascii_lowercase();
    let lower = lower.strip_suffix(".exe").unwrap_or(&lower).to_owned();
    if lower.is_empty() {
        return None;
    }
    if SHELL_FAMILIES.contains(&lower.as_str()) {
        Some(lower)
    } else {
        Some("other".to_owned())
    }
}

/// `Command`-kind calls only; other kinds have no shell family.
fn shell_family_for_call(kind: ToolKind, arguments: &Value) -> Option<String> {
    if kind != ToolKind::Command {
        return None;
    }
    let command = arguments
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| arguments.as_str())?;
    classify_shell_family(command)
}

/// Bounded allowlist mapping a file extension to a normalized language label
/// (issue #44). Extensions not listed here classify as `None` — "unknown",
/// not an invented label.
const LANGUAGE_EXTENSIONS: &[(&str, &str)] = &[
    ("rs", "rust"),
    ("ts", "typescript"),
    ("tsx", "typescript"),
    ("js", "javascript"),
    ("jsx", "javascript"),
    ("mjs", "javascript"),
    ("py", "python"),
    ("go", "go"),
    ("java", "java"),
    ("kt", "kotlin"),
    ("swift", "swift"),
    ("c", "c"),
    ("h", "c"),
    ("cpp", "cpp"),
    ("cc", "cpp"),
    ("hpp", "cpp"),
    ("cs", "csharp"),
    ("rb", "ruby"),
    ("php", "php"),
    ("sh", "shell"),
    ("bash", "shell"),
    ("ps1", "powershell"),
    ("sql", "sql"),
    ("md", "markdown"),
    ("json", "json"),
    ("yaml", "yaml"),
    ("yml", "yaml"),
    ("toml", "toml"),
    ("html", "html"),
    ("css", "css"),
    ("scss", "css"),
    ("svelte", "svelte"),
    ("vue", "vue"),
    ("proto", "protobuf"),
    ("graphql", "graphql"),
];

fn language_from_path(path: &str) -> Option<String> {
    let (_, extension) = path.rsplit_once('.')?;
    let lower = extension.to_ascii_lowercase();
    LANGUAGE_EXTENSIONS
        .iter()
        .find(|(candidate, _)| *candidate == lower)
        .map(|(_, language)| (*language).to_owned())
}

/// Looks only at path-shaped argument keys — never `command`/`query`, which
/// `resource_candidate` also accepts but which are not file paths.
fn language_for_call(arguments: &Value) -> Option<String> {
    ["path", "file_path"]
        .iter()
        .find_map(|key| arguments.get(*key))
        .and_then(Value::as_str)
        .and_then(language_from_path)
}

pub struct ToolCallInput<'a> {
    pub call_id: String,
    pub turn_id: Option<String>,
    pub harness: Harness,
    pub model: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub name: String,
    pub namespace: Option<&'a str>,
    pub arguments: &'a Value,
}

pub fn observe_call(observations: &mut Vec<ToolObservation>, input: ToolCallInput<'_>) {
    // Parsers own call-id deduplication so this hot path stays O(1). Both
    // harness formats repeat records during streaming/resume, and scanning
    // the full observation vector for every call made large sessions O(n²).
    if input.call_id.is_empty() {
        return;
    }
    let target = normalized_target(&input.name, input.arguments);
    let providers = tool_providers(&input.name, input.arguments);
    let effective_tools = effective_tools(&input.name, input.arguments);
    let resource_id = normalized_resource(input.arguments);
    let kind = classify_tool(&input.name);
    let origin = ToolOrigin::classify(kind, &providers);
    let shell_family = shell_family_for_call(kind, input.arguments);
    let language = language_for_call(input.arguments);
    observations.push(ToolObservation {
        call_id: input.call_id,
        turn_id: input.turn_id,
        harness: input.harness,
        model: input.model,
        timestamp: input.timestamp,
        kind,
        name: input.name,
        namespace: input
            .namespace
            // An invalid namespace cannot be shown or compared with
            // an otherwise valid unqualified declaration.
            .map(|value| {
                if crate::tool_catalog::safe_identifier(value) {
                    value.to_owned()
                } else {
                    String::new()
                }
            }),
        providers,
        effective_tools,
        target,
        resource_id,
        origin,
        shell_family,
        language,
        outcome: ToolOutcome::Pending,
        duration_ms: None,
        output_bytes: 0,
    });
}

pub fn observe_result(
    observations: &mut [ToolObservation],
    call_id: &str,
    outcome: ToolOutcome,
    duration_ms: Option<u64>,
    completed_at: Option<DateTime<Utc>>,
    output_bytes: u64,
) {
    if let Some(item) = observations
        .iter_mut()
        .rev()
        .find(|item| item.call_id == call_id)
    {
        item.outcome = outcome;
        let elapsed_ms = completed_at.and_then(|completed| {
            (completed - item.timestamp)
                .num_milliseconds()
                .try_into()
                .ok()
        });
        if duration_ms.is_some() || (item.duration_ms.is_none() && elapsed_ms.is_some()) {
            item.duration_ms = duration_ms.or(elapsed_ms);
        }
        item.output_bytes = item.output_bytes.max(output_bytes);
    }
}

/// Increments the 11 additive `ToolMetrics` counters for one observation.
/// Shared with the durable-ledger rollup read path (`history_store.rs`,
/// #107): both a live accumulation over in-memory observations and a
/// reconstruction from pooled sub-hour edge events must count a call
/// identically, or the two paths would silently diverge.
pub(crate) fn accumulate_observation(counters: &mut ToolMetrics, item: &ToolObservation) {
    counters.calls += 1;
    counters.output_bytes += item.output_bytes;
    counters.duration_ms += item.duration_ms.unwrap_or(0);
    match item.kind {
        ToolKind::Read => counters.reads += 1,
        ToolKind::Search => counters.searches += 1,
        ToolKind::Mutation => counters.mutations += 1,
        ToolKind::Command => counters.commands += 1,
        ToolKind::Other => counters.other += 1,
    }
    match item.outcome {
        ToolOutcome::Success => counters.successes += 1,
        ToolOutcome::Failure => counters.failures += 1,
        ToolOutcome::Pending | ToolOutcome::Unknown => counters.unknown += 1,
    }
    match item.origin {
        ToolOrigin::Core => counters.core_origin_calls += 1,
        ToolOrigin::Mcp => counters.mcp_origin_calls += 1,
        ToolOrigin::Provider => counters.provider_origin_calls += 1,
        ToolOrigin::Unknown => counters.unknown_origin_calls += 1,
    }
}

/// Derives the three non-additive `ToolMetrics` fields — `mutation_targets`,
/// `one_shot_mutations`, `retry_count` — from mutation-chain event counts
/// keyed by `(turn_id, target)`. This is the one formula both the in-memory
/// accumulator below and the durable-ledger rollup reconstruction
/// (`history_store.rs::compute_range_totals`, #107) use, so a chain that
/// straddles a rollup bucket or day boundary is still counted exactly once
/// rather than approximated by summing per-bucket derived fields.
pub fn mutation_chain_fields(counts: impl Iterator<Item = u64>) -> (u64, u64, u64) {
    let mut mutation_targets = 0u64;
    let mut one_shot_mutations = 0u64;
    let mut retry_count = 0u64;
    for count in counts {
        mutation_targets += 1;
        if count == 1 {
            one_shot_mutations += 1;
        }
        retry_count += count.saturating_sub(1);
    }
    (mutation_targets, one_shot_mutations, retry_count)
}

#[derive(Default)]
struct MetricsAccumulator<'a> {
    out: ToolMetrics,
    mutations: HashMap<(Option<&'a str>, Option<&'a str>), u64>,
}

impl<'a> MetricsAccumulator<'a> {
    fn push(&mut self, item: &'a ToolObservation) {
        accumulate_observation(&mut self.out, item);
        if item.kind == ToolKind::Mutation {
            *self
                .mutations
                .entry((item.turn_id.as_deref(), item.target.as_deref()))
                .or_default() += 1;
        }
    }

    fn finish(mut self) -> ToolMetrics {
        let (mutation_targets, one_shot_mutations, retry_count) =
            mutation_chain_fields(self.mutations.values().copied());
        self.out.mutation_targets = mutation_targets;
        self.out.one_shot_mutations = one_shot_mutations;
        self.out.retry_count = retry_count;
        self.out
    }
}

pub fn metrics<'a>(observations: impl Iterator<Item = &'a ToolObservation>) -> ToolMetrics {
    let mut accumulator = MetricsAccumulator::default();
    for item in observations {
        accumulator.push(item);
    }
    accumulator.finish()
}

pub fn metrics_with_models<'a>(
    observations: impl Iterator<Item = &'a ToolObservation>,
) -> (ToolMetrics, BTreeMap<String, ToolMetrics>) {
    let mut all = MetricsAccumulator::default();
    let mut by_model: BTreeMap<&'a str, MetricsAccumulator<'a>> = BTreeMap::new();
    for item in observations {
        all.push(item);
        if let Some(model) = item.model.as_deref() {
            by_model.entry(model).or_default().push(item);
        }
    }
    (
        all.finish(),
        by_model
            .into_iter()
            .map(|(model, accumulator)| (model.to_owned(), accumulator.finish()))
            .collect(),
    )
}

/// Increments one (dimension_kind, dimension_value) entry for a single call.
/// Shared by the in-memory accumulation below and the durable-ledger
/// edge-fact reconstruction (`history_store.rs`) so a call is counted
/// identically on both paths — the same discipline
/// `accumulate_observation` establishes for `ToolMetrics`.
pub fn accumulate_dimension_call(
    entry: &mut ToolDimensionMetrics,
    outcome: ToolOutcome,
    output_bytes: u64,
    duration_ms: Option<u64>,
) {
    entry.calls += 1;
    if outcome == ToolOutcome::Failure {
        entry.failures += 1;
    }
    entry.output_bytes += output_bytes;
    entry.duration_ms += duration_ms.unwrap_or(0);
}

/// Per-call open-set dimensions (issue #44): MCP server identity, shell
/// command family, and language. Keyed by (dimension_kind, dimension_value)
/// — an MCP call can contribute to several `mcp_server` entries at once
/// (bounded `providers`), while `shell_family`/`language` contribute at
/// most one entry per call. Does not include `context_source`, which is
/// derived from `TokenTotals` (see `context_source_breakdown`) rather than
/// individual tool calls.
pub fn tool_dimension_metrics<'a>(
    observations: impl Iterator<Item = &'a ToolObservation>,
) -> BTreeMap<(String, String), ToolDimensionMetrics> {
    let mut out: BTreeMap<(String, String), ToolDimensionMetrics> = BTreeMap::new();
    for item in observations {
        for provider in &item.providers {
            accumulate_dimension_call(
                out.entry(("mcp_server".to_owned(), provider.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
        if let Some(family) = &item.shell_family {
            accumulate_dimension_call(
                out.entry(("shell_family".to_owned(), family.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
        if let Some(language) = &item.language {
            accumulate_dimension_call(
                out.entry(("language".to_owned(), language.clone()))
                    .or_default(),
                item.outcome,
                item.output_bytes,
                item.duration_ms,
            );
        }
    }
    out
}

/// Bounded context-source breakdown (issue #44), derived purely from
/// `TokenTotals` — never from a new fact table — so it automatically
/// inherits the already-proven rollup/edge correctness of the token
/// windowing both `Session::range_totals_multi` and
/// `history_store::compute_range_totals` already perform. Per
/// `AGENTS.md`'s Claude Code subset convention, `input_tokens` already
/// includes `cached_input_tokens` (cache reads) and
/// `cache_creation_input_tokens` (cache writes) as disjoint subsets, so the
/// three buckets below are exhaustive and non-overlapping by construction:
///
/// - `conversation_cache`: reused prior context (`cached_input_tokens`) —
///   the one category the issue's own list ("conversation and cache") maps
///   directly onto a provider-reported number.
/// - `newly_cached_context`: freshly established cacheable context
///   (`cache_creation_input_tokens`; always 0 for providers without a cache-
///   write concept, e.g. Codex, Gemini CLI) — provider-attributed as its
///   own token kind, but not further separable into system prompt vs. tool
///   schemas vs. file content vs. conversation without inventing precision.
/// - `unknown`: the remainder (`input_tokens` minus the two subsets above)
///   — genuinely unattributable to a finer category with the signal
///   available; deliberately not split into "system", "tool schemas", or
///   "file reads" buckets, per the issue's "use unknown rather than
///   invented precision" mandate. Complementary, byte-denominated read
///   volume is available separately via the `mcp_server`/plain tool
///   `ToolKind::Read` output-byte totals — a different unit, not folded in
///   here.
///
/// Only non-zero buckets are emitted, matching the "absent means no data"
/// convention `RangeTotals::tool_dimensions` documents.
pub fn context_source_breakdown(tokens: &TokenTotals) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    if tokens.cached_input_tokens > 0 {
        out.insert("conversation_cache".to_owned(), tokens.cached_input_tokens);
    }
    if tokens.cache_creation_input_tokens > 0 {
        out.insert(
            "newly_cached_context".to_owned(),
            tokens.cache_creation_input_tokens,
        );
    }
    let unattributed = tokens
        .input_tokens
        .saturating_sub(tokens.cached_input_tokens)
        .saturating_sub(tokens.cache_creation_input_tokens);
    if unattributed > 0 {
        out.insert("unknown".to_owned(), unattributed);
    }
    out
}

/// Combines `tool_dimension_metrics` and `context_source_breakdown` into the
/// shape `RangeTotals::tool_dimensions` carries. Used by the in-memory
/// oracle (`Session::range_totals_multi`); the durable-ledger read path
/// (`history_store::compute_range_totals`) builds the equivalent structure
/// from rollup rows plus edge facts, reusing `accumulate_dimension_call` and
/// `context_source_breakdown` so both paths apply the same formulas.
pub fn dimension_totals<'a>(
    observations: impl Iterator<Item = &'a ToolObservation>,
    tokens: &TokenTotals,
) -> BTreeMap<String, BTreeMap<String, ToolDimensionMetrics>> {
    let mut out: BTreeMap<String, BTreeMap<String, ToolDimensionMetrics>> = BTreeMap::new();
    for ((kind, value), entry) in tool_dimension_metrics(observations) {
        out.entry(kind).or_default().insert(value, entry);
    }
    for (value, token_count) in context_source_breakdown(tokens) {
        out.entry("context_source".to_owned()).or_default().insert(
            value,
            ToolDimensionMetrics {
                tokens: token_count,
                ..Default::default()
            },
        );
    }
    out
}

fn contains_any(text: &str, terms: &[&str]) -> bool {
    terms.iter().any(|term| text.contains(term))
}

pub fn classify_turn(text: &str, tool: &ToolMetrics) -> TurnClassification {
    let value = text.to_ascii_lowercase();
    let (category, confidence, signals) =
        if contains_any(&value, &["test", "clippy", "lint", "validate", "verify"])
            || (tool.commands > 0 && tool.failures == 0 && contains_any(&value, &["pass", "check"]))
        {
            (TaskCategory::Testing, 0.9, vec!["testing-keyword"])
        } else if contains_any(&value, &["debug", "bug", "error", "fail", "diagnos", "fix"])
            || tool.failures > 0
        {
            (TaskCategory::Debugging, 0.85, vec!["debug-signal"])
        } else if contains_any(&value, &["review", "audit", "inspect", "assess"]) {
            (TaskCategory::Review, 0.85, vec!["review-keyword"])
        } else if contains_any(&value, &["plan", "design", "architect", "approach"]) {
            (TaskCategory::Planning, 0.8, vec!["planning-keyword"])
        } else if tool.mutations > 0
            || contains_any(&value, &["implement", "add", "build", "refactor", "code"])
        {
            (TaskCategory::Coding, 0.8, vec!["mutation-or-coding-signal"])
        } else if tool.reads + tool.searches > 0
            || contains_any(&value, &["explore", "find", "research", "understand"])
        {
            (
                TaskCategory::Exploration,
                0.75,
                vec!["read-or-search-signal"],
            )
        } else {
            (TaskCategory::Other, 0.3, vec!["no-strong-signal"])
        };
    TurnClassification {
        version: CLASSIFIER_VERSION,
        category,
        confidence,
        signals: signals.into_iter().map(str::to_owned).collect(),
    }
}

#[derive(Default)]
struct ReadStreak {
    current: usize,
    max: usize,
    timestamp: Option<DateTime<Utc>>,
    model: Option<String>,
    tool_name: String,
}

pub fn findings<'a>(
    observations: impl IntoIterator<Item = &'a ToolObservation>,
) -> Vec<OptimizationFinding> {
    let mut groups: BTreeMap<(String, String, String), Vec<&ToolObservation>> = BTreeMap::new();
    let mut target_activity: BTreeMap<(String, String), Vec<&ToolObservation>> = BTreeMap::new();
    let mut turn_calls: BTreeMap<String, Vec<&ToolObservation>> = BTreeMap::new();
    for item in observations {
        let turn = item.turn_id.clone().unwrap_or_else(|| "session".into());
        turn_calls.entry(turn.clone()).or_default().push(item);
        if let Some(target) = &item.target {
            let resource = item
                .resource_id
                .clone()
                .or_else(|| target.rsplit_once(':').map(|(_, hash)| hash.to_owned()))
                .unwrap_or_else(|| target.clone());
            target_activity
                .entry((turn.clone(), resource))
                .or_default()
                .push(item);
            groups
                .entry((turn, item.kind.as_str().into(), target.clone()))
                .or_default()
                .push(item);
        }
    }
    let mut out = Vec::new();

    // Re-reads are actionable only when the exact same successful request
    // occurs in one uninterrupted segment. Different line/page selectors are
    // different requests. A mutation of the private resource resets every
    // request streak; reads in later turns are evaluated independently.
    for ((turn, resource), mut items) in target_activity {
        items.sort_by_key(|item| item.timestamp);
        let mut streaks: BTreeMap<String, ReadStreak> = BTreeMap::new();
        for item in &items {
            match item.kind {
                ToolKind::Read
                    if item.outcome == ToolOutcome::Success && !is_volatile_read(&item.name) =>
                {
                    if let Some(target) = &item.target {
                        let entry = streaks.entry(target.clone()).or_insert_with(|| ReadStreak {
                            tool_name: item.name.clone(),
                            ..Default::default()
                        });
                        entry.current += 1;
                        if entry.current > entry.max {
                            entry.max = entry.current;
                            entry.timestamp = Some(item.timestamp);
                            entry.model = item.model.clone();
                            entry.tool_name = item.name.clone();
                        }
                    }
                }
                ToolKind::Mutation => {
                    for streak in streaks.values_mut() {
                        streak.current = 0;
                    }
                }
                _ => {}
            }
        }
        for (_, streak) in streaks {
            if streak.max >= REPEATED_READ_THRESHOLD {
                out.push(OptimizationFinding {
                    version: ANALYZER_VERSION,
                    rule_id: "repeated-read".into(),
                    severity: "info".into(),
                    confidence: "high".into(),
                    turn_id: (turn != "session").then_some(turn.clone()),
                    model: streak.model,
                    timestamp: streak.timestamp,
                    evidence: format!(
                        "{} identical successful {} requests to private target #{}",
                        streak.max,
                        streak.tool_name,
                        short_private_id(&resource)
                    ),
                    remediation:
                        "Reuse the prior result until the resource changes, or request the needed ranges together"
                            .into(),
                    occurrences: streak.max as u64,
                    avoidable_calls: streak.max.saturating_sub(1) as u64,
                });
            }
        }
    }

    for ((turn, kind, target), items) in groups {
        let failures = items
            .iter()
            .filter(|item| item.outcome == ToolOutcome::Failure)
            .count();
        let rule = if kind == "mutation"
            && items.len() >= CORRECTIVE_MUTATION_THRESHOLD
            && failures > 0
        {
            Some((
                "corrective-mutation",
                "warning",
                "Inspect the first mutation error and validate the intended change before retrying",
            ))
        } else if failures >= REPEATED_FAILURE_THRESHOLD {
            Some((
                "repeated-failure",
                "warning",
                "Stop retrying unchanged input; inspect the first error, adjust the tool request, then retry once",
                ))
        } else {
            None
        };
        if let Some((rule_id, severity, message)) = rule {
            let resource = items
                .last()
                .and_then(|item| item.resource_id.as_deref())
                .unwrap_or_else(|| {
                    target
                        .rsplit_once(':')
                        .map_or(target.as_str(), |(_, id)| id)
                });
            out.push(OptimizationFinding {
                version: ANALYZER_VERSION,
                rule_id: rule_id.into(),
                severity: severity.into(),
                confidence: "high".into(),
                turn_id: (turn != "session").then_some(turn),
                model: items.last().and_then(|item| item.model.clone()),
                timestamp: items.last().map(|item| item.timestamp),
                evidence: format!(
                    "{} {} attempts to private target #{}; {failures} failed",
                    items.len(),
                    items.last().map_or("tool", |item| item.name.as_str()),
                    short_private_id(resource)
                ),
                remediation: message.into(),
                occurrences: items.len() as u64,
                avoidable_calls: failures.saturating_sub(1) as u64,
            });
        }
    }
    for (turn, items) in turn_calls {
        let metrics = metrics(items.iter().copied());
        if items.len() > HIGH_TOOL_CHURN_THRESHOLD
            && (metrics.retry_count >= 4 || metrics.failures >= 4)
        {
            out.push(OptimizationFinding {
                version: ANALYZER_VERSION,
                rule_id: "high-tool-churn".into(),
                severity: "info".into(),
                confidence: "medium".into(),
                turn_id: (turn != "session").then_some(turn.clone()),
                model: items.last().and_then(|item| item.model.clone()),
                timestamp: items.last().map(|item| item.timestamp),
                evidence: format!(
                    "{} tool calls with {} retries and {} failures",
                    items.len(),
                    metrics.retry_count,
                    metrics.failures
                ),
                remediation:
                    "Review the failing or retried path first, then batch compatible independent calls"
                        .into(),
                occurrences: items.len() as u64,
                // This turn-wide signal overlaps target-specific retry findings;
                // keep it out of the avoidable-call total to prevent double counting.
                avoidable_calls: 0,
            });
        }
        let command_output_bytes: u64 = items
            .iter()
            .filter(|item| item.kind == ToolKind::Command)
            .map(|item| item.output_bytes)
            .sum();
        let command_calls = items
            .iter()
            .filter(|item| item.kind == ToolKind::Command)
            .count();
        if command_output_bytes > EXCESSIVE_OUTPUT_BYTES_THRESHOLD {
            out.push(OptimizationFinding {
                version: ANALYZER_VERSION,
                rule_id: "excessive-command-output".into(),
                severity: "warning".into(),
                confidence: "high".into(),
                turn_id: (turn != "session").then_some(turn.clone()),
                model: items.last().and_then(|item| item.model.clone()),
                timestamp: items.last().map(|item| item.timestamp),
                evidence: format!(
                    "{:.1} MiB captured across {command_calls} command calls",
                    command_output_bytes as f64 / (1024.0 * 1024.0)
                ),
                remediation: "Filter, paginate, or summarize command output at the source".into(),
                occurrences: command_calls as u64,
                avoidable_calls: 0,
            });
        }
    }
    out.sort_by(|a, b| {
        (b.severity == "warning")
            .cmp(&(a.severity == "warning"))
            .then_with(|| b.avoidable_calls.cmp(&a.avoidable_calls))
            .then_with(|| a.timestamp.cmp(&b.timestamp))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    out
}

fn is_volatile_read(name: &str) -> bool {
    let value = name.to_ascii_lowercase();
    [
        "status",
        "wait",
        "poll",
        "terminal",
        "get_goal",
        "list_agents",
        "read_thread",
    ]
    .iter()
    .any(|term| value.contains(term))
}

fn short_private_id(value: &str) -> String {
    let tail: String = value.chars().rev().take(8).collect();
    tail.chars().rev().collect()
}

pub fn category_totals(turns: &[crate::model::TurnInfo]) -> BTreeMap<TaskCategory, CategoryMetric> {
    let mut out = BTreeMap::new();
    for turn in turns {
        let category = turn.classification.category;
        let entry: &mut CategoryMetric = out.entry(category).or_default();
        entry.turns += 1;
        entry.tokens += &turn.tokens;
        entry.tool_calls += turn.tool_metrics.calls;
        if let Some(model) = &turn.model {
            let bucket = entry
                .buckets
                .iter_mut()
                .find(|bucket| bucket.model == *model && bucket.service_tier == turn.service_tier);
            match bucket {
                Some(bucket) => {
                    bucket.tokens += &turn.tokens;
                }
                None => entry.buckets.push(crate::model::TierBucket {
                    model: model.clone(),
                    service_tier: turn.service_tier.clone(),
                    tokens: turn.tokens.clone(),
                }),
            }
        }
    }
    for metric in out.values_mut() {
        metric.buckets.sort_by(|a, b| {
            a.model
                .cmp(&b.model)
                .then_with(|| a.service_tier.cmp(&b.service_tier))
        });
    }
    out
}

pub fn refresh_session(session: &mut crate::model::Session) {
    let mut all = MetricsAccumulator::default();
    let mut by_model: BTreeMap<&str, MetricsAccumulator<'_>> = BTreeMap::new();
    let mut by_turn: HashMap<&str, MetricsAccumulator<'_>> = HashMap::new();
    for observation in &session.tool_observations {
        all.push(observation);
        if let Some(model) = observation.model.as_deref() {
            by_model.entry(model).or_default().push(observation);
        }
        if let Some(turn_id) = observation.turn_id.as_deref() {
            by_turn.entry(turn_id).or_default().push(observation);
        }
    }
    session.tool_metrics = all.finish();
    session.tool_metrics_by_model.clear();
    for (model, accumulator) in by_model {
        session
            .tool_metrics_by_model
            .insert(model.to_owned(), accumulator.finish());
    }
    for turn in &mut session.turns {
        turn.tool_metrics = by_turn
            .remove(turn.turn_id.as_str())
            .map(MetricsAccumulator::finish)
            .unwrap_or_default();
        let text = format!(
            "{} {}",
            turn.user_message.as_deref().unwrap_or(""),
            turn.last_agent_message.as_deref().unwrap_or("")
        );
        turn.classification = classify_turn(&text, &turn.tool_metrics);
    }
    session.category_totals = category_totals(&session.turns);
    session.optimization_findings = findings(&session.tool_observations);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::codex_provider_id;

    #[test]
    fn target_identity_is_stable_and_does_not_retain_arguments() {
        let args = serde_json::json!({"path":"C:/private/example.rs","content":"secret"});
        let target = normalized_target("edit_file", &args).unwrap();
        assert_eq!(target, normalized_target("edit_file", &args).unwrap());
        assert!(!target.contains("private"));
        assert!(!target.contains("secret"));
        assert_eq!(normalized_resource(&args), normalized_resource(&args));
    }

    #[test]
    fn read_ranges_have_distinct_request_ids_but_share_a_resource() {
        let first = serde_json::json!({"path":"C:/private/example.rs","offset":1,"limit":50});
        let second = serde_json::json!({"path":"C:/private/example.rs","offset":51,"limit":50});
        assert_ne!(
            normalized_target("read_file", &first),
            normalized_target("read_file", &second)
        );
        assert_eq!(normalized_resource(&first), normalized_resource(&second));
    }

    #[test]
    fn mutation_metrics_define_one_shot_and_retry_counts() {
        let ts = Utc::now();
        let make = |id: &str, target: &str| ToolObservation {
            call_id: id.into(),
            turn_id: Some("t".into()),
            harness: codex_provider_id(),
            model: Some("m".into()),
            timestamp: ts,
            kind: ToolKind::Mutation,
            name: "edit".into(),
            namespace: None,
            providers: Vec::new(),
            effective_tools: vec!["edit".into()],
            target: Some(target.into()),
            resource_id: Some(target.into()),
            origin: ToolOrigin::Core,
            shell_family: None,
            language: None,
            outcome: ToolOutcome::Success,
            duration_ms: None,
            output_bytes: 0,
        };
        let items = [make("1", "a"), make("2", "b"), make("3", "b")];
        let result = metrics(items.iter());
        assert_eq!(result.mutation_targets, 2);
        assert_eq!(result.one_shot_mutations, 1);
        assert_eq!(result.retry_count, 1);
    }

    #[test]
    fn analyzer_suppresses_duplicate_findings_per_rule_target_turn() {
        let ts = Utc::now();
        let items: Vec<_> = (0..4)
            .map(|i| ToolObservation {
                call_id: i.to_string(),
                turn_id: Some("t".into()),
                harness: codex_provider_id(),
                model: None,
                timestamp: ts,
                kind: ToolKind::Read,
                name: "read".into(),
                namespace: None,
                providers: Vec::new(),
                effective_tools: vec!["read".into()],
                target: Some("read:abc".into()),
                resource_id: Some("abc".into()),
                origin: ToolOrigin::Core,
                shell_family: None,
                language: None,
                outcome: ToolOutcome::Success,
                duration_ms: None,
                output_bytes: 0,
            })
            .collect();
        let result = findings(&items);
        assert_eq!(
            result
                .iter()
                .filter(|f| f.rule_id == "repeated-read")
                .count(),
            1
        );
    }

    #[test]
    fn shell_family_matches_allowlisted_leading_token_and_falls_back_to_other() {
        assert_eq!(classify_shell_family("git status"), Some("git".into()));
        assert_eq!(
            classify_shell_family("  npm  test --watch"),
            Some("npm".into())
        );
        // Absolute/relative paths and a trailing .exe both normalize to the
        // bare allowlisted name.
        assert_eq!(
            classify_shell_family("/usr/bin/git log"),
            Some("git".into())
        );
        // A quoted leading token (a Windows path containing spaces) is read
        // up to its matching quote rather than split on the space inside it.
        assert_eq!(
            classify_shell_family(r#""C:\Program Files\Git\bin\git.exe" status"#),
            Some("git".into())
        );
        // A known interpreter wrapper is peeled off so the classified
        // family reflects the program actually being run.
        assert_eq!(
            classify_shell_family(r#"bash -lc "npm run build""#),
            Some("npm".into())
        );
        // An unrecognized leading token buckets to the safe "other" label,
        // never the raw command text.
        assert_eq!(
            classify_shell_family("some-internal-tool --flag secret-arg"),
            Some("other".into())
        );
        assert_eq!(classify_shell_family(""), None);
    }

    #[test]
    fn shell_family_is_only_computed_for_command_kind_calls() {
        let args = serde_json::json!({"command": "git status"});
        assert_eq!(
            shell_family_for_call(ToolKind::Command, &args),
            Some("git".into())
        );
        assert_eq!(shell_family_for_call(ToolKind::Read, &args), None);
        assert_eq!(shell_family_for_call(ToolKind::Other, &args), None);
    }

    #[test]
    fn language_is_classified_from_allowlisted_extensions_and_none_otherwise() {
        assert_eq!(
            language_for_call(&serde_json::json!({"path": "/repo/src/main.rs"})),
            Some("rust".into())
        );
        assert_eq!(
            language_for_call(&serde_json::json!({"file_path": "C:\\repo\\app.tsx"})),
            Some("typescript".into())
        );
        // Unrecognized extension: honestly unknown, not an invented label.
        assert_eq!(
            language_for_call(&serde_json::json!({"path": "/repo/data.bin"})),
            None
        );
        // `command`/`query` are not path keys, even though
        // `resource_candidate` (a different function) accepts them.
        assert_eq!(
            language_for_call(&serde_json::json!({"command": "cat main.rs"})),
            None
        );
    }

    #[test]
    fn context_source_breakdown_is_exhaustive_and_non_overlapping() {
        let tokens = TokenTotals {
            input_tokens: 100,
            cached_input_tokens: 30,
            cache_creation_input_tokens: 20,
            output_tokens: 5,
            reasoning_output_tokens: 0,
            total_tokens: 105,
            ..Default::default()
        };
        let breakdown = context_source_breakdown(&tokens);
        assert_eq!(breakdown["conversation_cache"], 30);
        assert_eq!(breakdown["newly_cached_context"], 20);
        assert_eq!(breakdown["unknown"], 50); // 100 - 30 - 20
        assert_eq!(breakdown.values().sum::<u64>(), tokens.input_tokens);

        // Zero-valued buckets are omitted, not emitted as zero rows.
        let all_cached = TokenTotals {
            input_tokens: 30,
            cached_input_tokens: 30,
            cache_creation_input_tokens: 0,
            output_tokens: 0,
            reasoning_output_tokens: 0,
            total_tokens: 30,
            ..Default::default()
        };
        let breakdown = context_source_breakdown(&all_cached);
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown["conversation_cache"], 30);
    }

    #[test]
    fn dimension_totals_combines_tool_calls_and_context_source_without_double_counting() {
        let ts = Utc::now();
        let make = |id: &str, providers: &[&str], shell_family: Option<&str>| ToolObservation {
            call_id: id.into(),
            turn_id: Some("t".into()),
            harness: codex_provider_id(),
            model: Some("m".into()),
            timestamp: ts,
            kind: if shell_family.is_some() {
                ToolKind::Command
            } else {
                ToolKind::Read
            },
            name: "tool".into(),
            namespace: None,
            providers: providers.iter().map(|p| (*p).to_string()).collect(),
            effective_tools: Vec::new(),
            target: None,
            resource_id: None,
            origin: ToolOrigin::Core,
            shell_family: shell_family.map(str::to_owned),
            language: None,
            outcome: ToolOutcome::Success,
            duration_ms: Some(5),
            output_bytes: 10,
        };
        let items = [
            make("1", &["alpha"], None),
            make("2", &["alpha"], None),
            make("3", &[], Some("npm")),
        ];
        let tokens = TokenTotals {
            input_tokens: 50,
            cached_input_tokens: 20,
            cache_creation_input_tokens: 0,
            output_tokens: 0,
            reasoning_output_tokens: 0,
            total_tokens: 50,
            ..Default::default()
        };
        let totals = dimension_totals(items.iter(), &tokens);
        assert_eq!(totals["mcp_server"]["alpha"].calls, 2);
        assert_eq!(totals["mcp_server"]["alpha"].output_bytes, 20);
        assert_eq!(totals["shell_family"]["npm"].calls, 1);
        assert_eq!(totals["context_source"]["conversation_cache"].tokens, 20);
        assert_eq!(totals["context_source"]["unknown"].tokens, 30);
        // context_source carries no call-shaped counters, and tool-call
        // dimensions carry no tokens.
        assert_eq!(totals["context_source"]["conversation_cache"].calls, 0);
        assert_eq!(totals["mcp_server"]["alpha"].tokens, 0);
    }

    #[test]
    fn classifier_is_ordered_deterministic_and_handles_ambiguous_text() {
        let none = ToolMetrics::default();
        assert_eq!(
            classify_turn("write tests and fix a bug", &none).category,
            TaskCategory::Testing
        );
        assert_eq!(
            classify_turn("fix a bug after review", &none).category,
            TaskCategory::Debugging
        );
        assert_eq!(
            classify_turn("review the architecture plan", &none).category,
            TaskCategory::Review
        );
        assert_eq!(
            classify_turn("design an approach", &none).category,
            TaskCategory::Planning
        );
        assert_eq!(
            classify_turn("implement the feature", &none).category,
            TaskCategory::Coding
        );
        assert_eq!(
            classify_turn("research the current flow", &none).category,
            TaskCategory::Exploration
        );
        let unknown = classify_turn("hello", &none);
        assert_eq!(unknown.category, TaskCategory::Other);
        assert_eq!(unknown.version, CLASSIFIER_VERSION);
        assert_eq!(unknown.signals, vec!["no-strong-signal"]);

        let mut tools = ToolMetrics {
            mutations: 1,
            ..Default::default()
        };
        assert_eq!(
            classify_turn("continue", &tools).category,
            TaskCategory::Coding
        );
        tools.failures = 1;
        assert_eq!(
            classify_turn("continue", &tools).category,
            TaskCategory::Debugging
        );
    }

    fn observation(
        id: usize,
        kind: ToolKind,
        target: Option<&str>,
        outcome: ToolOutcome,
        output_bytes: u64,
    ) -> ToolObservation {
        ToolObservation {
            call_id: id.to_string(),
            turn_id: Some("t".into()),
            harness: codex_provider_id(),
            model: Some("m".into()),
            timestamp: DateTime::from_timestamp(id as i64, 0).unwrap(),
            kind,
            name: "synthetic".into(),
            namespace: None,
            providers: Vec::new(),
            effective_tools: vec!["synthetic".into()],
            target: target.map(str::to_owned),
            resource_id: target.map(|target| {
                target
                    .rsplit_once(':')
                    .map_or(target, |(_, resource)| resource)
                    .to_owned()
            }),
            origin: ToolOrigin::classify(kind, &[]),
            shell_family: None,
            language: None,
            outcome,
            duration_ms: None,
            output_bytes,
        }
    }

    #[test]
    fn analyzer_resets_repeated_reads_after_a_mutation() {
        let items = vec![
            observation(1, ToolKind::Read, Some("read:a"), ToolOutcome::Success, 0),
            observation(2, ToolKind::Read, Some("read:a"), ToolOutcome::Success, 0),
            observation(
                3,
                ToolKind::Mutation,
                Some("read:a"),
                ToolOutcome::Success,
                0,
            ),
            observation(4, ToolKind::Read, Some("read:a"), ToolOutcome::Success, 0),
            observation(5, ToolKind::Read, Some("read:a"), ToolOutcome::Success, 0),
        ];
        assert!(!findings(&items)
            .iter()
            .any(|item| item.rule_id == "repeated-read"));
    }

    #[test]
    fn analyzer_emits_each_initial_rule_with_bounded_evidence() {
        let mut items = vec![
            observation(
                1,
                ToolKind::Mutation,
                Some("mutation:a"),
                ToolOutcome::Success,
                0,
            ),
            observation(
                2,
                ToolKind::Mutation,
                Some("mutation:a"),
                ToolOutcome::Failure,
                0,
            ),
            observation(
                3,
                ToolKind::Command,
                Some("command:b"),
                ToolOutcome::Failure,
                700_000,
            ),
            observation(
                4,
                ToolKind::Command,
                Some("command:b"),
                ToolOutcome::Failure,
                700_000,
            ),
        ];
        for id in 5..=9 {
            items.push(observation(
                id,
                ToolKind::Other,
                None,
                ToolOutcome::Success,
                0,
            ));
        }
        let result = findings(&items);
        for rule in [
            "corrective-mutation",
            "repeated-failure",
            "excessive-command-output",
        ] {
            assert!(
                result.iter().any(|item| item.rule_id == rule),
                "missing {rule}"
            );
        }
        assert!(result.iter().all(|item| item.evidence.len() < 160));
    }

    #[test]
    fn classifies_tools_and_hashes_targets() {
        assert_eq!(classify_tool("Read"), ToolKind::Read);
    }

    #[test]
    fn extracts_providers_and_effective_tools_from_direct_and_orchestrated_calls() {
        let direct_name = "mcp__alpha_server__code_search";
        assert_eq!(
            tool_providers(direct_name, &Value::Null),
            vec!["alpha_server"]
        );
        assert_eq!(
            effective_tools(direct_name, &Value::Null),
            vec!["mcp__alpha_server__code_search"]
        );

        let arguments = serde_json::json!({
            "input": "await tools.mcp__alpha_server__code_search({}); await tools.exec_command({}); await tools.mcp__beta__lookup({});"
        });
        assert_eq!(
            tool_providers("exec", &arguments),
            vec!["alpha_server", "beta"]
        );
        assert_eq!(
            effective_tools("exec", &arguments),
            vec![
                "mcp__alpha_server__code_search",
                "exec_command",
                "mcp__beta__lookup"
            ]
        );
    }

    #[test]
    fn analyzer_does_not_treat_successful_iterative_edits_as_corrections() {
        let items = vec![
            observation(
                1,
                ToolKind::Mutation,
                Some("mutation:a"),
                ToolOutcome::Success,
                0,
            ),
            observation(
                2,
                ToolKind::Mutation,
                Some("mutation:a"),
                ToolOutcome::Success,
                0,
            ),
        ];
        assert!(!findings(&items)
            .iter()
            .any(|item| item.rule_id == "corrective-mutation"));
    }

    #[test]
    fn analyzer_excludes_volatile_reads_and_neutral_ratios() {
        let volatile: Vec<_> = (1..=8)
            .map(|id| {
                let mut item = observation(
                    id,
                    ToolKind::Read,
                    Some("read:status"),
                    ToolOutcome::Success,
                    0,
                );
                item.name = "read_thread_terminal".into();
                item
            })
            .collect();
        assert!(findings(&volatile).is_empty());
    }
}
