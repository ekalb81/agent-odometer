use crate::model::Session;
use crate::paths::strip_verbatim_prefix;
use std::borrow::Borrow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

const CODEX_PROVIDER_ID: &str = "codex";
const CLAUDE_CODE_PROVIDER_ID: &str = "claude_code";
const GEMINI_CLI_PROVIDER_ID: &str = "gemini_cli";
const ANTIGRAVITY_PROVIDER_ID: &str = "antigravity";

/// Stable, provider-owned identifier. This intentionally remains separate
/// from `Harness` while persisted sessions and the frontend still use that
/// compatibility type.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId(Arc<str>);

impl ProviderId {
    pub fn new(value: impl AsRef<str>) -> anyhow::Result<Self> {
        let value = value.as_ref();
        let mut chars = value.chars();
        let valid = chars.next().is_some_and(|first| first.is_ascii_lowercase())
            && chars.all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-')
            });
        if !valid {
            anyhow::bail!(
                "provider id must start with a lowercase ASCII letter and contain only lowercase letters, digits, '_' or '-'"
            );
        }
        Ok(Self(Arc::from(value)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ProviderId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

// Serialized as the bare id string so it is wire- and storage-compatible with
// the snake_case strings the legacy Harness enum has always persisted.
impl serde::Serialize for ProviderId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ProviderId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(serde::de::Error::custom)
    }
}

impl fmt::Debug for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ProviderId")
            .field(&self.as_str())
            .finish()
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProviderId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

pub fn codex_provider_id() -> ProviderId {
    ProviderId::new(CODEX_PROVIDER_ID).expect("built-in provider id is valid")
}

pub fn claude_code_provider_id() -> ProviderId {
    ProviderId::new(CLAUDE_CODE_PROVIDER_ID).expect("built-in provider id is valid")
}

pub fn gemini_cli_provider_id() -> ProviderId {
    ProviderId::new(GEMINI_CLI_PROVIDER_ID).expect("built-in provider id is valid")
}

pub fn antigravity_provider_id() -> ProviderId {
    ProviderId::new(ANTIGRAVITY_PROVIDER_ID).expect("built-in provider id is valid")
}

/// Capability flags that let generic UI/pricing surfaces branch on what a
/// provider actually supports instead of comparing provider ids directly
/// (issue #40 entry condition: quota source, currency, and deep-link support
/// were "blessed" `harness == "codex"` / `"claude_code"` comparisons scattered
/// through the pricing/quota paths and `SessionsView`/`SubscriptionUsage`,
/// left in place by #102 because a two-provider world gave no signal about
/// the right shape. A third provider forces the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub archived_sources: bool,
    pub session_index: bool,
    /// The rate-card currency key this provider's usage prices into (see
    /// `RateCard::currencies` in `rates.rs` / `harnessCurrency` in
    /// `currency.ts`). Codex uses its own plan-credit unit ("credits");
    /// every other current provider prices directly in "USD". This is a
    /// capability rather than a fixed enum so a future provider with its own
    /// native unit does not require another closed match arm.
    pub currency: &'static str,
    /// Whether Odometer can open this provider's session in its native app
    /// via a deep link (`open_task_in_chatgpt`). Only Codex has one today.
    pub deep_link: bool,
    /// Whether this provider's local transcripts carry account-wide
    /// rate-limit/quota snapshots usable by the Subscription Usage view.
    /// Distinct from `diagnostics::QuotaHealth`, which reports on a live
    /// polled quota API that no provider implements yet.
    pub quota_source: bool,
    /// Issue #44 open-set tool/context dimensions. `false` means this
    /// provider's transcript shape is not corroborated to support that
    /// dimension in this codebase — the UI must render it as
    /// "unavailable", never a fabricated zero. All four dimensions are
    /// computed generically in `telemetry.rs` from data every provider's
    /// tool-call arguments already carry (name, `providers`, `command`,
    /// `path`/`file_path` keys, token totals); a `false` flag here means
    /// this provider's real tool-name/argument shape for that mechanism is
    /// unverified against real transcripts, not that the code path is
    /// provider-specific.
    ///
    /// Whether MCP server identity (`mcp__<server>__<tool>` naming or an
    /// orchestration payload referencing it) is corroborated for this
    /// provider.
    pub mcp_dimension: bool,
    /// Whether safe shell-command-family classification (a `command`
    /// string argument on a `Command`-kind tool) is corroborated for this
    /// provider.
    pub shell_dimension: bool,
    /// Whether language classification (a `path`/`file_path` argument key)
    /// is corroborated for this provider. Low-risk and provider-agnostic —
    /// worst case is more `None`s, never a wrong label — so this is `true`
    /// for every current provider.
    pub language_dimension: bool,
    /// Whether context-source breakdown (derived from `TokenTotals`, which
    /// every provider populates) is available. `true` for every current
    /// provider. Gemini CLI and older Codex records have no explicit
    /// cache-write count and report 0 for `newly_cached_context`.
    pub context_dimension: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    pub id: ProviderId,
    pub display_name: &'static str,
    pub capabilities: ProviderCapabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderSourceKind {
    Live,
    Archived,
}

impl ProviderSourceKind {
    pub fn is_archived(self) -> bool {
        matches!(self, Self::Archived)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSource {
    provider_id: ProviderId,
    root: PathBuf,
    kind: ProviderSourceKind,
}

impl ProviderSource {
    pub fn new(provider_id: ProviderId, root: PathBuf, kind: ProviderSourceKind) -> Self {
        Self {
            provider_id,
            root,
            kind,
        }
    }

    pub fn provider_id(&self) -> &ProviderId {
        &self.provider_id
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn kind(&self) -> ProviderSourceKind {
        self.kind
    }
}

/// Immutable, pre-validated source ownership used by both bulk scanning and
/// incremental watching. Construction fails before any file access when a
/// provider is unknown or roots can assign one path to different owners.
#[derive(Debug, Clone)]
pub struct ProviderSourceSet {
    sources: Arc<[ProviderSource]>,
}

impl ProviderSourceSet {
    pub fn empty() -> Self {
        Self {
            sources: Arc::from(Vec::<ProviderSource>::new().into_boxed_slice()),
        }
    }

    pub fn try_new(sources: impl IntoIterator<Item = ProviderSource>) -> anyhow::Result<Self> {
        let registry = ProviderRegistry::builtin();
        let mut unique = Vec::<ProviderSource>::new();

        for source in sources {
            if source.root.as_os_str().is_empty() {
                anyhow::bail!("provider source root must not be empty");
            }
            let adapter = registry
                .adapter(source.provider_id())
                .ok_or_else(|| anyhow::anyhow!("unknown provider id '{}'", source.provider_id()))?;
            if source.kind().is_archived() && !adapter.descriptor().capabilities.archived_sources {
                anyhow::bail!(
                    "provider '{}' does not support archived sources",
                    source.provider_id()
                );
            }

            if let Some(existing) = unique.iter().find(|existing| {
                roots_overlap(existing.root(), source.root()) && !same_owner(existing, &source)
            }) {
                anyhow::bail!(
                    "overlapping provider roots {:?} and {:?} have ambiguous ownership",
                    existing.root(),
                    source.root()
                );
            }

            // An existing ancestor already covers this exact owner. Conversely,
            // replace covered descendants when the broader root arrives later.
            if unique.iter().any(|existing| {
                same_owner(existing, &source) && root_contains(existing.root(), source.root())
            }) {
                continue;
            }
            unique.retain(|existing| {
                !(same_owner(existing, &source) && root_contains(source.root(), existing.root()))
            });
            unique.push(source);
        }

        for (index, left) in unique.iter().enumerate() {
            for right in &unique[index + 1..] {
                if roots_overlap(left.root(), right.root()) && !same_owner(left, right) {
                    anyhow::bail!(
                        "overlapping provider roots {:?} and {:?} have ambiguous ownership",
                        left.root(),
                        right.root()
                    );
                }
            }
        }

        Ok(Self {
            sources: Arc::from(unique.into_boxed_slice()),
        })
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &ProviderSource> {
        self.sources.iter()
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Returns the most-specific configured root for a path. Validation
    /// guarantees overlapping matches all have the same provider and kind.
    pub fn resolve(&self, path: &Path) -> Option<&ProviderSource> {
        let path = strip_verbatim_prefix(path);
        self.sources
            .iter()
            .filter_map(|source| {
                let root = strip_verbatim_prefix(source.root());
                lexical_path_starts_with(&path, &root).then(|| (source, root.components().count()))
            })
            .max_by_key(|(_, depth)| *depth)
            .map(|(source, _)| source)
    }
}

pub trait IncrementalProviderParser: Send + Sync {
    fn parse_to_end(&mut self) -> anyhow::Result<bool>;
    fn session(&self) -> Option<&Session>;
}

impl IncrementalProviderParser for crate::parser::SessionParser {
    fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        crate::parser::SessionParser::parse_to_end(self)
    }

    fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }
}

impl IncrementalProviderParser for crate::claude_parser::ClaudeSessionParser {
    fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        crate::claude_parser::ClaudeSessionParser::parse_to_end(self)
    }

    fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }
}

impl IncrementalProviderParser for crate::gemini_parser::GeminiSessionParser {
    fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        crate::gemini_parser::GeminiSessionParser::parse_to_end(self)
    }

    fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }
}

pub trait ProviderAdapter: Send + Sync {
    fn descriptor(&self) -> &'static ProviderDescriptor;

    /// Pure path classification. Watchers also call this after removal, so an
    /// implementation must not require the file to exist or read its content.
    fn accepts_path(&self, path: &Path) -> bool;

    /// A companion-file change can require re-reading the canonical transcript.
    fn transcript_for_companion(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    /// The scan cache is path-addressed for compatibility. Guard every hit
    /// against current ownership so config changes cannot serve a session
    /// parsed by the previous provider or live/archive classification.
    fn accepts_cached_session(&self, session: &Session, kind: ProviderSourceKind) -> bool;

    /// The scan cache only tracks the transcript's stamp.
    fn uses_scan_cache(&self) -> bool {
        true
    }

    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        crate::scanner::walk_provider_files(root, |path| self.accepts_path(path))
    }

    fn watch_targets(&self, root: &Path) -> Vec<(PathBuf, notify::RecursiveMode)> {
        vec![(root.to_path_buf(), notify::RecursiveMode::Recursive)]
    }

    fn parse_file(&self, path: &Path, kind: ProviderSourceKind) -> anyhow::Result<Option<Session>>;

    fn incremental_parser(
        &self,
        path: PathBuf,
        kind: ProviderSourceKind,
    ) -> anyhow::Result<Box<dyn IncrementalProviderParser>>;
}

struct CodexAdapter;
struct ClaudeCodeAdapter;
struct GeminiCliAdapter;
struct AntigravityAdapter;

static ANTIGRAVITY_DESCRIPTOR: LazyLock<ProviderDescriptor> =
    LazyLock::new(|| ProviderDescriptor {
        id: antigravity_provider_id(),
        display_name: "Antigravity",
        capabilities: ProviderCapabilities {
            archived_sources: false,
            session_index: false,
            currency: "USD",
            deep_link: false,
            quota_source: false,
            mcp_dimension: false,
            shell_dimension: false,
            language_dimension: false,
            context_dimension: true,
        },
    });

static CODEX_DESCRIPTOR: LazyLock<ProviderDescriptor> = LazyLock::new(|| ProviderDescriptor {
    id: codex_provider_id(),
    display_name: "Codex",
    capabilities: ProviderCapabilities {
        archived_sources: true,
        session_index: true,
        currency: "credits",
        deep_link: true,
        quota_source: true,
        // Corroborated by `parser_tests.rs`'s
        // `parses_custom_tool_calls_and_tags_nested_mcp_providers`: Codex
        // tags MCP calls via an orchestration payload referencing
        // `tools.mcp__<server>__<tool>`, and `shell_command`'s `command`
        // argument is a plain string (see the same test fixtures).
        mcp_dimension: true,
        shell_dimension: true,
        language_dimension: true,
        context_dimension: true,
    },
});

static CLAUDE_CODE_DESCRIPTOR: LazyLock<ProviderDescriptor> =
    LazyLock::new(|| ProviderDescriptor {
        id: claude_code_provider_id(),
        display_name: "Claude Code",
        capabilities: ProviderCapabilities {
            archived_sources: false,
            session_index: false,
            currency: "USD",
            deep_link: false,
            quota_source: false,
            // Corroborated by `claude_parser_tests.rs` and this crate's own
            // `mcp__<server>__<tool>` tool-name convention (direct, not via
            // an orchestration wrapper like Codex) and `Bash`'s `command`
            // string argument.
            mcp_dimension: true,
            shell_dimension: true,
            language_dimension: true,
            context_dimension: true,
        },
    });

/// Gemini CLI (`google-gemini/gemini-cli`) session logs. Evidence for this
/// shape comes from the tool's own session-management docs and from two
/// independent third-party local-usage parsers (`ccusage`, `codeburn`) that
/// read real installs; see the issue #40 PR body for citations. Only the
/// JSONL session format (Gemini CLI >= 0.39) is supported: it is the one
/// shape that fits Odometer's append-only, byte-offset incremental model.
/// The earlier single-JSON-document-per-session format (<= 0.38) cannot be
/// parsed incrementally without risking a partial/invalid JSON read while the
/// CLI is still writing it, so it is deliberately left unsupported rather
/// than guessed at.
static GEMINI_CLI_DESCRIPTOR: LazyLock<ProviderDescriptor> = LazyLock::new(|| ProviderDescriptor {
    id: gemini_cli_provider_id(),
    display_name: "Gemini CLI",
    capabilities: ProviderCapabilities {
        archived_sources: false,
        session_index: false,
        currency: "USD",
        deep_link: false,
        quota_source: false,
        // Unlike Codex/Claude Code, this module's own doc comment states
        // Gemini CLI's on-disk shape is reconstructed from docs and two
        // third-party tools, not a real transcript corroborating tool-call
        // argument shapes — there is no test in this codebase confirming
        // Gemini CLI's MCP tool-naming convention or that its shell tool's
        // arguments carry a `command` string the same way. Render as
        // unavailable rather than guess.
        mcp_dimension: false,
        shell_dimension: false,
        // Low-risk, generic path-key heuristic (see the capability's own
        // doc comment) — kept available.
        language_dimension: true,
        context_dimension: true,
    },
});

impl ProviderAdapter for CodexAdapter {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        &CODEX_DESCRIPTOR
    }

    fn accepts_path(&self, path: &Path) -> bool {
        is_jsonl(path) || crate::parser::is_zst_jsonl_path(path)
    }

    fn accepts_cached_session(&self, session: &Session, kind: ProviderSourceKind) -> bool {
        session.harness == codex_provider_id() && session.archived == kind.is_archived()
    }

    fn parse_file(&self, path: &Path, kind: ProviderSourceKind) -> anyhow::Result<Option<Session>> {
        crate::parser::parse_file(path, kind.is_archived())
    }

    fn incremental_parser(
        &self,
        path: PathBuf,
        kind: ProviderSourceKind,
    ) -> anyhow::Result<Box<dyn IncrementalProviderParser>> {
        Ok(Box::new(crate::parser::SessionParser::new(
            path,
            kind.is_archived(),
        )))
    }
}

impl ProviderAdapter for ClaudeCodeAdapter {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        &CLAUDE_CODE_DESCRIPTOR
    }

    fn accepts_path(&self, path: &Path) -> bool {
        is_jsonl(path) || crate::parser::is_zst_jsonl_path(path)
    }

    fn accepts_cached_session(&self, session: &Session, kind: ProviderSourceKind) -> bool {
        session.harness == claude_code_provider_id() && !kind.is_archived() && !session.archived
    }

    fn parse_file(&self, path: &Path, kind: ProviderSourceKind) -> anyhow::Result<Option<Session>> {
        ensure_live_only(self.descriptor(), kind)?;
        crate::claude_parser::parse_file(path)
    }

    fn incremental_parser(
        &self,
        path: PathBuf,
        kind: ProviderSourceKind,
    ) -> anyhow::Result<Box<dyn IncrementalProviderParser>> {
        ensure_live_only(self.descriptor(), kind)?;
        Ok(Box::new(crate::claude_parser::ClaudeSessionParser::new(
            path,
        )))
    }
}

impl ProviderAdapter for GeminiCliAdapter {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        &GEMINI_CLI_DESCRIPTOR
    }

    fn accepts_path(&self, path: &Path) -> bool {
        is_gemini_session_jsonl(path)
    }

    fn accepts_cached_session(&self, session: &Session, kind: ProviderSourceKind) -> bool {
        session.harness == gemini_cli_provider_id() && !kind.is_archived() && !session.archived
    }

    fn parse_file(&self, path: &Path, kind: ProviderSourceKind) -> anyhow::Result<Option<Session>> {
        ensure_live_only(self.descriptor(), kind)?;
        crate::gemini_parser::parse_file(path)
    }

    fn incremental_parser(
        &self,
        path: PathBuf,
        kind: ProviderSourceKind,
    ) -> anyhow::Result<Box<dyn IncrementalProviderParser>> {
        ensure_live_only(self.descriptor(), kind)?;
        Ok(Box::new(crate::gemini_parser::GeminiSessionParser::new(
            path,
        )))
    }
}

impl ProviderAdapter for AntigravityAdapter {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        &ANTIGRAVITY_DESCRIPTOR
    }

    fn accepts_path(&self, path: &Path) -> bool {
        crate::antigravity_parser::conversation(path).is_some()
    }

    fn transcript_for_companion(&self, path: &Path) -> Option<PathBuf> {
        crate::antigravity_parser::transcript_for_database(path)
    }

    fn accepts_cached_session(&self, _session: &Session, _kind: ProviderSourceKind) -> bool {
        false
    }

    fn uses_scan_cache(&self) -> bool {
        false
    }

    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        crate::antigravity_parser::discover_files(root)
    }

    fn watch_targets(&self, root: &Path) -> Vec<(PathBuf, notify::RecursiveMode)> {
        crate::antigravity_parser::watch_targets(root)
    }

    fn parse_file(&self, path: &Path, kind: ProviderSourceKind) -> anyhow::Result<Option<Session>> {
        ensure_live_only(self.descriptor(), kind)?;
        crate::antigravity_parser::parse_file(path)
    }

    fn incremental_parser(
        &self,
        path: PathBuf,
        kind: ProviderSourceKind,
    ) -> anyhow::Result<Box<dyn IncrementalProviderParser>> {
        ensure_live_only(self.descriptor(), kind)?;
        Ok(Box::new(crate::antigravity_parser::AntigravityParser::new(
            path,
        )))
    }
}

fn ensure_live_only(
    descriptor: &ProviderDescriptor,
    kind: ProviderSourceKind,
) -> anyhow::Result<()> {
    if kind.is_archived() && !descriptor.capabilities.archived_sources {
        anyhow::bail!(
            "provider '{}' does not support archived sources",
            descriptor.id
        );
    }
    Ok(())
}

static CODEX_ADAPTER: CodexAdapter = CodexAdapter;
static CLAUDE_CODE_ADAPTER: ClaudeCodeAdapter = ClaudeCodeAdapter;
static GEMINI_CLI_ADAPTER: GeminiCliAdapter = GeminiCliAdapter;
static ANTIGRAVITY_ADAPTER: AntigravityAdapter = AntigravityAdapter;
static BUILTIN_ADAPTERS: [&'static dyn ProviderAdapter; 4] = [
    &CODEX_ADAPTER,
    &CLAUDE_CODE_ADAPTER,
    &GEMINI_CLI_ADAPTER,
    &ANTIGRAVITY_ADAPTER,
];

#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderRegistry;

impl ProviderRegistry {
    pub fn builtin() -> &'static Self {
        static REGISTRY: ProviderRegistry = ProviderRegistry;
        &REGISTRY
    }

    pub fn adapters(&self) -> impl ExactSizeIterator<Item = &'static dyn ProviderAdapter> {
        BUILTIN_ADAPTERS.iter().copied()
    }

    pub fn descriptors(&self) -> impl ExactSizeIterator<Item = &'static ProviderDescriptor> {
        self.adapters().map(ProviderAdapter::descriptor)
    }

    pub fn adapter(&self, provider_id: &ProviderId) -> Option<&'static dyn ProviderAdapter> {
        self.adapters()
            .find(|adapter| &adapter.descriptor().id == provider_id)
    }
}

fn same_owner(left: &ProviderSource, right: &ProviderSource) -> bool {
    left.provider_id == right.provider_id && left.kind == right.kind
}

pub(crate) fn roots_overlap(left: &Path, right: &Path) -> bool {
    let left = strip_verbatim_prefix(left);
    let right = strip_verbatim_prefix(right);
    lexical_path_starts_with(&left, &right) || lexical_path_starts_with(&right, &left)
}

fn root_contains(parent: &Path, child: &Path) -> bool {
    let parent = strip_verbatim_prefix(parent);
    lexical_path_starts_with(&strip_verbatim_prefix(child), &parent)
}

// Routing operates on path spellings, including Windows ledger keys whose
// ASCII case is folded. The transcript reader separately verifies canonical
// containment and identity on the opened file before returning records.
#[cfg(windows)]
fn lexical_path_starts_with(path: &Path, root: &Path) -> bool {
    use std::path::{Component, Prefix};

    let mut actual = path.components();
    root.components().all(|expected| {
        actual
            .next()
            .is_some_and(|actual| match (actual, expected) {
                (Component::Prefix(actual), Component::Prefix(expected)) => {
                    match (actual.kind(), expected.kind()) {
                        (Prefix::UNC(server, share), Prefix::UNC(root_server, root_share)) => {
                            server.eq_ignore_ascii_case(root_server)
                                && share.eq_ignore_ascii_case(root_share)
                        }
                        (actual, expected) => actual == expected,
                    }
                }
                (Component::Normal(actual), Component::Normal(expected)) => {
                    actual.eq_ignore_ascii_case(expected)
                }
                (actual, expected) => actual == expected,
            })
    })
}

#[cfg(not(windows))]
fn lexical_path_starts_with(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
}

/// Gemini CLI's `~/.gemini/tmp/<project-hash>/` directory also holds
/// unrelated `.json` checkpoint files under a sibling `checkpoints/`
/// directory (see module docs on `GEMINI_CLI_DESCRIPTOR`). Restricting
/// acceptance to `.jsonl` files named `session-*` under a `chats` directory
/// keeps a broad configured root (the tool's whole `tmp` directory) from
/// picking up files that are not session transcripts.
fn is_gemini_session_jsonl(path: &Path) -> bool {
    if !is_jsonl(path) {
        return false;
    }
    let file_stem_matches = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.starts_with("session-"));
    let under_chats_dir = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("chats");
    file_stem_matches && under_chats_dir
}

#[cfg(test)]
mod tests {
    use super::ProviderId;
    use crate::paths::strip_verbatim_prefix;
    use std::path::Path;

    #[test]
    fn provider_id_serde_round_trips_as_bare_string() {
        let id = ProviderId::new("claude_code").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"claude_code\"");
        let back: ProviderId = serde_json::from_str("\"claude_code\"").unwrap();
        assert_eq!(back, id);
        // Legacy Harness snake_case strings deserialize unchanged.
        let codex: ProviderId = serde_json::from_str("\"codex\"").unwrap();
        assert_eq!(codex.as_str(), "codex");
        // Validation still applies on the deserialization path.
        assert!(serde_json::from_str::<ProviderId>("\"Not Valid\"").is_err());
        assert!(serde_json::from_str::<ProviderId>("\"\"").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_provider_routing_preserves_root_depth_and_rejects_case_alias_ambiguity() {
        use super::{
            claude_code_provider_id, codex_provider_id, ProviderSource, ProviderSourceKind,
            ProviderSourceSet,
        };
        use std::{path::PathBuf, sync::Arc};

        let parent = ProviderSource::new(
            codex_provider_id(),
            PathBuf::from(r"C:\Odometer\Sessions"),
            ProviderSourceKind::Live,
        );
        let child = ProviderSource::new(
            codex_provider_id(),
            PathBuf::from(r"\\?\C:\Odometer\SESSIONS\Nested"),
            ProviderSourceKind::Live,
        );
        let file = Path::new("c:/odometer/sessions/nested/session.jsonl");
        // The constructor coalesces same-owner nested roots. Keep both here
        // to exercise the resolver's most-specific match directly.
        let set = ProviderSourceSet {
            sources: Arc::from(vec![parent.clone(), child.clone()]),
        };
        assert_eq!(set.resolve(file), Some(&child));
        assert!(set
            .resolve(Path::new("c:/odometer/sessions-other/session.jsonl"))
            .is_none());

        let coalesced = ProviderSourceSet::try_new([child.clone(), parent.clone()]).unwrap();
        assert_eq!(coalesced.len(), 1);
        assert_eq!(coalesced.resolve(file), Some(&parent));
        let other = ProviderSource::new(
            claude_code_provider_id(),
            child.root().to_owned(),
            ProviderSourceKind::Live,
        );
        let conflict = ProviderSourceSet::try_new([parent, other]).unwrap_err();
        assert!(conflict.to_string().contains("ambiguous ownership"));

        let unc = ProviderSourceSet::try_new([ProviderSource::new(
            codex_provider_id(),
            PathBuf::from(r"\\?\UNC\Server\Share\Sessions"),
            ProviderSourceKind::Live,
        )])
        .unwrap();
        assert!(unc
            .resolve(Path::new("//server/share/sessions/thread.jsonl"))
            .is_some());
        assert!(unc
            .resolve(Path::new("//server/other/sessions/thread.jsonl"))
            .is_none());
    }

    #[test]
    fn verbatim_prefix_normalization_preserves_disk_and_unc_roots() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\sessions\thread.jsonl")).as_ref(),
            Path::new(r"C:\sessions\thread.jsonl")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\sessions\thread.jsonl"))
                .as_ref(),
            Path::new(r"\\server\share\sessions\thread.jsonl")
        );
    }
}
