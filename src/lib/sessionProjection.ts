import { hasVerifiedTokens, unavailableTokens } from './accountingAvailability';
import {
  harnessCurrency,
} from './currency';
import type {
  Harness,
  PricingBasis,
  RangeTotals,
  RateCard,
  SessionSummary,
  SummaryPricing,
  RangePricing,
  CurrentPricing,
  ToolMetrics,
  TokenTotals,
} from './types';
import type { DimensionTotals } from './toolDimensions';

export type ViewScope = Harness | 'all';

export interface SessionFilterState {
  search: string;
  dateFrom: string;
  dateTo: string;
  model: string;
  showActive: boolean;
  showArchived: boolean;
  showSubagents: boolean;
  /** Saved absolute instants survive timezone changes and DST repeated hours. */
  utcBounds?: { from: string | null; to: string | null };
}

export interface SessionProjection<T extends SessionSummary = SessionSummary> {
  session: T;
  tokens: TokenTotals;
  planCost: number;
  legacyPlanCost: number;
  currentPricing?: CurrentPricing;
  apiCost: number | null;
  displayCost: number;
  pricingAvailable: boolean;
  currency: string;
  missingModels: string[];
  unpricedModels: string[];
  /** Aggregate buckets omit event timestamps and request input, so a dated
   * conditional API scenario cannot be computed honestly here. */
  timeAwareApiStatus: 'unavailable_requires_request_history' | null;
  pricingCatalogAvailable: boolean;
  rateCardVersion: number | null;
  rateCardFetchedAt: string | null;
}

const projectionCache = new WeakMap<SessionSummary, {
  rates: RateCard | null;
  range: RangeTotals | undefined;
  dateScoped: boolean;
  pricing: RangePricing | undefined;
  tokens: TokenTotals;
  value: SessionProjection;
}>();

export interface ModelMetric {
  harness: Harness;
  model: string;
  tokens: TokenTotals;
  cost: number;
  currency: string;
  fallbackUsed: boolean;
  unpriced: boolean;
  /** Provenance for `cost` — see rates.rs PricingBasis. */
  basis: PricingBasis;
  tools: ToolMetrics;
}

export function defaultFilters(): SessionFilterState {
  return {
    search: '',
    dateFrom: '',
    dateTo: '',
    model: '',
    showActive: true,
    showArchived: true,
    showSubagents: true,
  };
}

export function zeroTotals(): TokenTotals {
  return {
    input_tokens: 0,
    cached_input_tokens: 0,
    cache_creation_input_tokens: 0,
    output_tokens: 0,
    reasoning_output_tokens: 0,
    total_tokens: 0,
  };
}

export function addTotals(target: TokenTotals, value: TokenTotals): void {
  target.input_tokens += value.input_tokens;
  target.cached_input_tokens += value.cached_input_tokens;
  target.cache_creation_input_tokens += value.cache_creation_input_tokens;
  if (value.cache_creation_5m_input_tokens) {
    target.cache_creation_5m_input_tokens = (target.cache_creation_5m_input_tokens ?? 0) + value.cache_creation_5m_input_tokens;
  }
  if (value.cache_creation_1h_input_tokens) {
    target.cache_creation_1h_input_tokens = (target.cache_creation_1h_input_tokens ?? 0) + value.cache_creation_1h_input_tokens;
  }
  target.output_tokens += value.output_tokens;
  target.reasoning_output_tokens += value.reasoning_output_tokens;
  target.total_tokens += value.total_tokens;
}

export function zeroToolMetrics(): ToolMetrics {
  return { calls: 0, reads: 0, searches: 0, mutations: 0, commands: 0, other: 0,
    successes: 0, failures: 0, unknown: 0, mutation_targets: 0, one_shot_mutations: 0,
    retry_count: 0, duration_ms: 0, output_bytes: 0,
    core_origin_calls: 0, mcp_origin_calls: 0, provider_origin_calls: 0, unknown_origin_calls: 0 };
}

function addToolMetrics(target: ToolMetrics, value: ToolMetrics): void {
  // The issue #44 origin-breakdown fields are optional on ToolMetrics (older
  // fixtures and historical data may omit them), so fall back to 0 rather
  // than propagating `undefined` into the running total.
  for (const key of Object.keys(target) as (keyof ToolMetrics)[]) {
    target[key] = (target[key] ?? 0) + (value[key] ?? 0);
  }
}

export function toUtcIso(local: string): string | null {
  if (!local) return null;
  const date = new Date(local);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
}

export function filterBounds(filters: SessionFilterState): { from: string | null; to: string | null } {
  return filters.utcBounds ?? { from: toUtcIso(filters.dateFrom), to: toUtcIso(filters.dateTo) };
}

export function isSubagent(session: SessionSummary): boolean {
  return Boolean(
    session.parent_thread_id || session.agent_path || session.source === 'subagent',
  );
}

export function sessionName(session: Pick<
  SessionSummary,
  'thread_name' | 'first_user_message' | 'working_directory' | 'id'
>): string {
  if (session.thread_name) return session.thread_name;
  if (session.first_user_message) return session.first_user_message;
  if (session.working_directory) {
    const parts = session.working_directory.replace(/\\/g, '/').split('/');
    const base = parts[parts.length - 1];
    if (base) return base;
  }
  return session.id.slice(0, 8);
}

/** The working directory's final path segment.
 *
 * This is a fallback, not the grid's label. A directory is only a repository
 * if it is actually inside a working tree, and its final segment is often a
 * fragment that identifies nothing — the grid resolves the repository through
 * `resolve_working_directories` and falls back here only until that resolves,
 * or if it fails. Kept because the segment is stable and allocation-free. */
export function repositoryLabel(session: Pick<SessionSummary, 'working_directory'>): string | null {
  if (!session.working_directory) return null;
  const parts = session.working_directory.replace(/\\/g, '/').split('/').filter(Boolean);
  return parts.at(-1) || null;
}

export function filterSessions<T extends SessionSummary>(
  sessions: Iterable<T>,
  scope: ViewScope,
  filters: SessionFilterState,
  includeDate = true,
): T[] {
  const search = filters.search.toLowerCase();
  const from = includeDate ? filterBounds(filters).from : null;
  const to = includeDate ? filterBounds(filters).to : null;
  const fromMs = from ? Date.parse(from) : Number.NaN;
  const toMs = to ? Date.parse(to) : Number.NaN;
  const result: T[] = [];

  for (const session of sessions) {
    if (scope !== 'all' && session.harness !== scope) continue;
    if (session.archived && !filters.showArchived) continue;
    if (!session.archived && !filters.showActive) continue;
    if (!filters.showSubagents && isSubagent(session)) continue;
    if (filters.model && session.model !== filters.model) continue;
    if (Number.isFinite(fromMs) && Date.parse(session.last_event_at) < fromMs) continue;
    if (Number.isFinite(toMs) && Date.parse(session.started_at) > toMs) continue;
    if (search) {
      const haystack = [
        session.thread_name ?? '',
        session.id,
        session.first_user_message ?? '',
        session.working_directory ?? '',
        session.agent_path ?? '',
        session.agent_nickname ?? '',
        session.harness,
      ]
        .join('\0')
        .toLowerCase();
      if (!haystack.includes(search)) continue;
    }
    result.push(session);
  }

  return result;
}

export function usesApiPricing(session: SessionSummary, rates: RateCard): boolean {
  return session.harness === 'codex' && Object.keys(rates.api_models ?? {}).length > 0;
}

export function displayCurrency(session: SessionSummary, rates: RateCard, pricing?: RangePricing): string {
  return usesApiPricing(session, rates) ? 'USD' : session.harness === 'codex' && pricing?.current ? 'purchased credits' : harnessCurrency(rates, session.harness);
}

export function projectSession<T extends SessionSummary>(
  session: T,
  rates: RateCard | null,
  range: RangeTotals | undefined,
  dateScoped: boolean,
  pricing: RangePricing | undefined = dateScoped ? range?.pricing : undefined,
  tokens: TokenTotals = dateScoped ? (range?.tokens ?? zeroTotals()) : session.tokens_total,
): SessionProjection<T> {
  const cached = projectionCache.get(session);
  if (cached && cached.rates === rates && cached.range === range && cached.dateScoped === dateScoped && cached.pricing === pricing && cached.tokens === tokens) {
    return cached.value as SessionProjection<T>;
  }
  if (!rates || !pricing) {
    const value: SessionProjection<T> = {
      session,
      tokens,
      planCost: Number.NaN,
      legacyPlanCost: Number.NaN,
      apiCost: null,
      displayCost: Number.NaN,
      pricingAvailable: false,
      // Rates have not loaded yet, so `harnessCurrency` (which reads
      // `rates.currencies`) is not available. Codex is the only provider
      // priced in its own plan-credit unit; every other registered provider
      // prices directly in USD (see `ProviderCapabilities.currency`).
      currency: session.harness === 'codex' ? 'credits' : 'USD',
      missingModels: [],
      unpricedModels: [],
      timeAwareApiStatus: null,
      pricingCatalogAvailable: false,
      rateCardVersion: null,
      rateCardFetchedAt: null,
    };
    projectionCache.set(session, { rates, range, dateScoped, pricing, tokens, value });
    return value;
  }

  const selected = primarySurfaces(pricing);
  const plan = selected.plan!;
  const api = selected.api ?? null;
  const useApi = usesApiPricing(session, rates);
  const directApiCost = api && api.missing_models.length === 0 && api.unpriced_models.length === 0
    ? api.total
    : null;

  const value: SessionProjection<T> = {
    session,
    tokens,
    planCost: plan.total,
    legacyPlanCost: pricing.plan.total,
    currentPricing: pricing.current,
    // Exports use this field as a direct-rate estimate. Fallback-priced or
    // unavailable models stay explicit instead of becoming a misleading $0.
    apiCost: directApiCost,
    displayCost: useApi ? (api?.total ?? Number.NaN) : plan.total,
    pricingAvailable: !useApi || api !== null,
    currency: useApi ? 'USD' : pricing.current ? 'purchased credits' : harnessCurrency(rates, session.harness),
    missingModels: useApi ? (api?.missing_models ?? []) : plan.missing_models,
    unpricedModels: useApi ? (api?.unpriced_models ?? []) : plan.unpriced_models,
    timeAwareApiStatus: rates.pricing_catalog.rate_periods.some((period) =>
      period.surface === (session.harness === 'codex' ? 'openai_api_usd' : (session.harness === 'gemini_cli' || session.harness === 'antigravity') ? 'gemini_api_usd' : 'anthropic_api_usd'))
      ? 'unavailable_requires_request_history'
      : null,
    pricingCatalogAvailable: rates.pricing_catalog.rate_periods.length > 0,
    rateCardVersion: rates.version,
    rateCardFetchedAt: rates.fetched_at,
  };
  projectionCache.set(session, { rates, range, dateScoped, pricing, tokens, value });
  return value;
}

export function projectSessions<T extends SessionSummary>(
  sessions: Iterable<T>,
  rates: RateCard | null,
  ranges: Record<string, RangeTotals>,
  dateScoped: boolean,
  summaries: Record<string, SummaryPricing> = {},
  ready = false,
  accountingReady = ready,
): Map<string, SessionProjection<T>> {
  const result = new Map<string, SessionProjection<T>>();
  for (const session of sessions) {
    const tokens = accountingReady ? dateScoped
      ? (ranges[session.storage_id]?.tokens ?? zeroTotals())
      : summaries[session.storage_id]?.tokens : undefined;
    const verified = hasVerifiedTokens(tokens);
    const pricing = ready && verified ? dateScoped
      ? (ranges[session.storage_id]?.pricing ?? (!ranges[session.storage_id] ? emptyPricing(session.harness, rates) : undefined))
      : summaries[session.storage_id]?.pricing : undefined;
    result.set(session.storage_id, projectSession(session, rates, ranges[session.storage_id], dateScoped,
      pricing, verified ? tokens : unavailableTokens()));
  }
  return result;
}

/** Select already-priced current estimates; legacy fields remain compatibility data. */
export function primarySurfaces(pricing: RangePricing | undefined) {
  return { plan: pricing?.current?.purchased_credits ?? pricing?.plan, api: pricing?.current?.api_estimate ?? pricing?.api };
}

/** A successfully queried window with no record contains no usage. */
export function emptyPricing(harness: Harness, rates: RateCard | null): RangePricing {
  const plan = { total: 0, by_model: [], missing_models: [], unpriced_models: [] };
  return { plan, api: harness === 'codex' && rates && Object.keys(rates.api_models).length ? plan : null };
}

export function aggregateModelMetrics<T extends SessionSummary>(
  sessions: Iterable<T>,
  ranges: Record<string, RangeTotals> | null,
  rates: RateCard | null,
): ModelMetric[] {
  if (!ranges || !rates) return [];
  const grouped = new Map<string, ModelMetric>();
  const modelBases = new Map<string, PricingBasis>();
  const confidence: Record<PricingBasis, number> = {
    direct: 0, free_local: 0, subscription: 0, stale: 3, aliased: 1, floating_alias: 1, estimated: 2, fallback: 3, unavailable: 4,
  };

  for (const session of sessions) {
    const range = ranges[session.storage_id];
    if (!range) continue;
    for (const bucket of range.buckets) {
      const key = `${session.harness}\0${bucket.model}`;

      let metric = grouped.get(key);
      if (!metric) {
        metric = {
          harness: session.harness,
          model: bucket.model,
          tokens: zeroTotals(),
          cost: 0,
          currency: displayCurrency(session, rates, range.pricing),
          fallbackUsed: false,
          unpriced: false,
          basis: 'unavailable',
          tools: zeroToolMetrics(),
        };
        grouped.set(key, metric);
      }
      addTotals(metric.tokens, bucket.tokens);

    }
    // by_model already combines service tiers; apply each model price once.
    const selected = primarySurfaces(range.pricing);
    const surface = usesApiPricing(session, rates) ? selected.api : selected.plan;
    for (const model of new Set(range.buckets.map((bucket) => bucket.model))) {
      const metric = grouped.get(`${session.harness}\0${model}`)!;
      const priced = surface?.by_model.find((entry) => entry.model === model);
      metric.cost += priced?.cost ?? Number.NaN;
      metric.fallbackUsed ||= priced?.basis === 'fallback' || (priced !== undefined && surface?.missing_models.includes(model) === true);
      metric.unpriced ||= priced?.unpriced ?? false;
      const basis = priced?.basis ?? 'unavailable';
      const key = `${session.harness}\0${model}`;
      const previous = modelBases.get(key);
      metric.basis = previous && confidence[previous] >= confidence[basis] ? previous : basis;
      modelBases.set(key, metric.basis);
    }
    for (const [model, tools] of Object.entries(range.tool_metrics_by_model ?? {})) {
      const key = `${session.harness}\0${model}`;
      let metric = grouped.get(key);
      if (!metric) {
        metric = { harness: session.harness, model, tokens: zeroTotals(), cost: 0,
          currency: displayCurrency(session, rates, range.pricing), fallbackUsed: false, unpriced: false,
          basis: 'unavailable', tools: zeroToolMetrics() };
        grouped.set(key, metric);
      }
      addToolMetrics(metric.tools, tools);
    }
  }

  return [...grouped.values()].sort((a, b) => {
    if (!Number.isFinite(a.cost)) return Number.isFinite(b.cost) ? 1 : 0;
    if (!Number.isFinite(b.cost)) return -1;
    return b.cost - a.cost;
  });
}

function csvCell(value: string | number | boolean | null): string {
  if (value === null) return '';
  let text = String(value);
  if (typeof value === 'string' && /^[=+\-@\t\r]/.test(text)) {
    text = `'${text}`;
  }
  return /[",\r\n]/.test(text) ? `"${text.replace(/"/g, '""')}"` : text;
}

export function exportRows<T extends SessionSummary>(
  projections: Iterable<SessionProjection<T>>,
  includeWorkingDirectory = false,
): Record<string, string | number | boolean | null>[] {
  return [...projections].map(({
    session,
    tokens,
    planCost,
    legacyPlanCost,
    currentPricing,
    apiCost,
    currency,
    missingModels,
    unpricedModels,
    timeAwareApiStatus,
    pricingCatalogAvailable,
    rateCardVersion,
    rateCardFetchedAt,
  }) => {
    const row: Record<string, string | number | boolean | null> = {
      id: session.id,
      storage_id: session.storage_id,
      harness: session.harness,
      name: session.thread_name ?? session.id.slice(0, 8),
      started_at: session.started_at,
      last_event_at: session.last_event_at,
      archived: session.archived,
      source_availability: session.source_availability,
      lifecycle: session.lifecycle ?? 'present',
      subagent: isSubagent(session),
      parent_thread_id: session.parent_thread_id,
      model: session.model,
      turns: session.total_turns,
      input_tokens: tokens.input_tokens,
      cached_input_tokens: tokens.cached_input_tokens,
      cache_creation_input_tokens: tokens.cache_creation_input_tokens,
      output_tokens: tokens.output_tokens,
      reasoning_output_tokens: tokens.reasoning_output_tokens,
      total_tokens: tokens.total_tokens,
      codex_current_as_of: currentPricing?.as_of ?? null,
      codex_included_allowance_basis: currentPricing?.included_allowance_basis ?? (currentPricing ? "standard_purchased_credit_rate_reference" : null),
      codex_purchased_missing_models: currentPricing?.purchased_credits.missing_models.join(";") ?? null,
      codex_purchased_unpriced_models: currentPricing?.purchased_credits.unpriced_models.join(";") ?? null,
      codex_included_missing_models: currentPricing?.included_allowance.missing_models.join(";") ?? null,
      codex_included_unpriced_models: currentPricing?.included_allowance.unpriced_models.join(";") ?? null,
      codex_api_missing_models: currentPricing?.api_estimate.missing_models.join(";") ?? null,
      codex_api_unpriced_models: currentPricing?.api_estimate.unpriced_models.join(";") ?? null,
      codex_purchased_credit_estimate: currentPricing && currentPricing.purchased_credits.unpriced_models.length === 0 ? currentPricing.purchased_credits.total : null,
      codex_included_allowance_credit_equivalent_estimate: currentPricing && currentPricing.included_allowance.unpriced_models.length === 0 ? currentPricing.included_allowance.total : null,
      codex_api_base_estimate: currentPricing && currentPricing.api_estimate.unpriced_models.length === 0 ? currentPricing.api_estimate.total : null,
      codex_plan_surface: session.harness === 'codex' ? 'legacy_reference' : null,
      codex_credits: session.harness === 'codex' && Number.isFinite(legacyPlanCost) ? legacyPlanCost : null,
      codex_estimated_api_usd: session.harness === 'codex' ? apiCost : null,
      codex_time_aware_api_usd: null,
      codex_time_aware_api_status: session.harness === 'codex' ? timeAwareApiStatus : null,
      time_aware_api_status: timeAwareApiStatus,
      pricing_catalog_available: pricingCatalogAvailable,
      rate_card_version: rateCardVersion,
      rate_card_fetched_at: rateCardFetchedAt,
      cache_write_pricing: session.harness === 'codex' && pricingCatalogAvailable && tokens.cache_creation_input_tokens === 0
        ? 'unmodeled_not_observed'
        : null,
      claude_estimated_usd: session.harness === 'claude_code' && Number.isFinite(planCost) ? planCost : null,
      display_currency: currency,
      fallback_models: missingModels.join(';'),
      unpriced_models: unpricedModels.join(';'),
    };
    if (includeWorkingDirectory) row.working_directory = session.working_directory;
    return row;
  });
}

export function rowsToCsv(rows: Record<string, string | number | boolean | null>[]): string {
  if (rows.length === 0) return '';
  const headers = Object.keys(rows[0]);
  const lines = [headers.map(csvCell).join(',')];
  for (const row of rows) lines.push(headers.map((header) => csvCell(row[header])).join(','));
  return `${lines.join('\r\n')}\r\n`;
}

/**
 * Flattens issue #44's aggregate tool/context dimension totals (MCP server,
 * shell command family, language, context source) into export rows — one
 * row per (dimension_kind, dimension_value) pair, sorted for a stable diff
 * between exports of the same view.
 *
 * Privacy boundary (unchanged from the values already rendered in
 * `ToolImpact.svelte`): `dimension_value` is always one of a bounded,
 * argument-free label — an MCP server identifier (from
 * `ToolObservation.providers`, never raw call arguments), a shell-family
 * allowlist entry (unrecognized commands already collapsed server-side to
 * `"other"`, never the raw command line), a language-extension allowlist
 * entry, or a fixed context-source bucket name. None of these are hashes —
 * there is nothing here that could be reversed to raw content because raw
 * content was never retained in the first place, on either the ledger or
 * this export path.
 */
export function dimensionExportRows(
  totals: DimensionTotals,
): import('./types').ToolDimensionExportRow[] {
  const rows: import('./types').ToolDimensionExportRow[] = [];
  for (const kind of Object.keys(totals).sort()) {
    const values = totals[kind as keyof DimensionTotals];
    if (!values) continue;
    for (const value of Object.keys(values).sort()) {
      const metrics = values[value];
      rows.push({
        dimension_kind: kind,
        dimension_value: value,
        calls: metrics.calls,
        failures: metrics.failures,
        output_bytes: metrics.output_bytes,
        duration_ms: metrics.duration_ms,
        tokens: metrics.tokens,
      });
    }
  }
  return rows;
}

/** Minimum a row needs to be ordered: identity plus its day-group anchor. */
export interface OrderableSession {
  storage_id: string;
  startedMs: number;
}

export interface OrderOptions<T extends OrderableSession> {
  /** Storage id of the row's parent, or null when it is a top-level thread. */
  parentOf: (session: T) => string | null;
  /** Parents whose subagent rows are hidden. Ignored when flat. */
  collapsed?: ReadonlySet<string>;
  /**
   * Flat drops the parent/child nesting so the caller's sort ranks every
   * thread against every other. Tree keeps children directly beneath their
   * parent, which means a child can never outrank its parent.
   */
  flat?: boolean;
  /** When true in tree mode, order each parent's immediate children by start time ascending so run 1/N appears above 2/N. */
  childrenChronological?: boolean;
}

/**
 * Orders already-sorted rows for the session grid and reports which day group
 * each row belongs to.
 *
 * In tree mode a child inherits its parent's anchor, so a nested row never
 * splits a day section — but a subagent that ran today under a weeks-old
 * parent is then filed under the parent's start day. Flat mode anchors every
 * row to its own start time, which is what makes long-lived parents with many
 * short subagent runs readable.
 */
export function orderSessionsForDisplay<T extends OrderableSession>(
  sorted: readonly T[],
  options: OrderOptions<T>,
): { list: T[]; anchorMs: Map<string, number> } {
  const anchorMs = new Map<string, number>();
  if (options.flat) {
    for (const session of sorted) anchorMs.set(session.storage_id, session.startedMs);
    return { list: [...sorted], anchorMs };
  }

  const collapsed = options.collapsed ?? new Set<string>();
  const ids = new Set(sorted.map((session) => session.storage_id));
  const children = new Map<string, T[]>();
  const roots: T[] = [];
  for (const session of sorted) {
    const parentId = options.parentOf(session);
    // A child whose parent was filtered out becomes a root rather than
    // disappearing with it.
    if (parentId && ids.has(parentId)) {
      const arr = children.get(parentId);
      if (arr) arr.push(session);
      else children.set(parentId, [session]);
    } else {
      roots.push(session);
    }
  }

  const list: T[] = [];
  const seen = new Set<string>();
  // Descendants of a collapsed parent: withheld on purpose, so the
  // unreachable sweep below must not resurrect them as top-level rows.
  const withheld = new Set<string>();
  const withhold = (id: string) => {
    for (const child of children.get(id) ?? []) {
      if (withheld.has(child.storage_id)) continue;
      withheld.add(child.storage_id);
      withhold(child.storage_id);
    }
  };
  const append = (session: T, anchor: number) => {
    // Guards against a cyclic parent chain from corrupt lineage metadata.
    if (seen.has(session.storage_id)) return;
    seen.add(session.storage_id);
    list.push(session);
    anchorMs.set(session.storage_id, anchor);
    if (collapsed.has(session.storage_id)) {
      withhold(session.storage_id);
      return;
    }
    const kids = children.get(session.storage_id);
    if (kids) {
      const orderedKids = options.childrenChronological ? [...kids].sort((a, b) => a.startedMs - b.startedMs) : kids;
      for (const child of orderedKids) append(child, anchor);
    }
  };
  for (const root of roots) append(root, root.startedMs);
  // A parent cycle leaves its members unreachable from every root. Emit them
  // at top level rather than dropping rows the caller filtered in.
  for (const session of sorted) {
    if (!seen.has(session.storage_id) && !withheld.has(session.storage_id)) {
      append(session, session.startedMs);
    }
  }
  return { list, anchorMs };
}

/** Below this, a shared prefix is still informative enough to keep. */
const SIBLING_PREFIX_MIN = 24;

/**
 * Strips the uninformative shared prefix from a set of sibling subagent names.
 *
 * Fan-out spawns children from one templated prompt, so their names are
 * identical for hundreds of characters and the grid shows N rows of the same
 * truncated text. Cutting at the first divergence — snapped back to a word
 * boundary — surfaces the part that actually differs.
 *
 * Returns names unchanged when there is only one sibling, when the shared
 * prefix is short enough to be meaningful on its own, or when the names are
 * wholly identical (nothing to reveal, so the caller's ordinal is the only
 * available disambiguator).
 */
export function disambiguateSiblingNames(names: readonly string[]): string[] {
  if (names.length < 2) return [...names];

  let prefix = names[0];
  for (const name of names.slice(1)) {
    let index = 0;
    const max = Math.min(prefix.length, name.length);
    while (index < max && prefix[index] === name[index]) index += 1;
    prefix = prefix.slice(0, index);
    if (prefix.length < SIBLING_PREFIX_MIN) return [...names];
  }

  // Every name identical: there is no divergent span to show.
  if (names.every((name) => name.length === prefix.length)) return [...names];

  // Snap back to a word boundary so the visible text starts mid-phrase rather
  // than mid-word. Falls back to the raw cut when the prefix has no space.
  const boundary = prefix.lastIndexOf(' ');
  const cut = boundary >= SIBLING_PREFIX_MIN ? boundary + 1 : prefix.length;
  return names.map((name) => {
    const rest = name.slice(cut).trimStart();
    return rest ? `…${rest}` : name;
  });
}

/**
 * True when a zero cost means "not measured" rather than "cost nothing".
 *
 * A session whose every priceable model lacks a published rate produces a
 * total of exactly zero. Rendering that as `0.00` asserts the run was free,
 * which for a multi-million-token subagent is the opposite of what happened.
 */
export function costIsUnmeasured(
  unpricedModels: readonly string[] | undefined,
  displayCost: number,
): boolean {
  return (unpricedModels?.length ?? 0) > 0 && displayCost === 0;
}
