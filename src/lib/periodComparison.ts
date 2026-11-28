import { hasVerifiedTokens } from './accountingAvailability';
import { toLocalInputValue } from './dateRange';
import { addTotals, displayCurrency, primarySurfaces, sessionName, usesApiPricing, zeroTotals } from './sessionProjection';
import type { RangeTotals, RateCard, SessionSummary } from './types';

export type Dates = { startA: string; endA: string; startB: string; endB: string };
export type PeriodSide = 0 | 1;
type RangeMap = Record<string, RangeTotals>;
type Pair<T> = [T, T];

export function defaultPeriods(now = new Date()): Dates {
  const day = (offset: number) => {
    const date = new Date(now);
    date.setDate(date.getDate() + offset);
    return toLocalInputValue(date).split('T')[0];
  };
  return { startA: day(-14), endA: day(-8), startB: day(-7), endB: day(-1) };
}

export function periodBounds(dates: Dates) {
  const bound = (date: string) => {
    const value = new Date(`${date}T00:00:00`);
    if (!/^\d{4}-\d{2}-\d{2}$/.test(date) || !Number.isFinite(+value) || toLocalInputValue(value).split('T')[0] !== date) {
      throw new Error('Choose a valid start and end date for both periods.');
    }
    return value;
  };
  return ([[dates.startA, dates.endA], [dates.startB, dates.endB]] as const).map(([start, end]) => {
    const from = bound(start);
    const last = bound(end);
    if (from > last) throw new Error('Each end date must fall on or after its start date.');
    last.setDate(last.getDate() + 1);
    last.setHours(0, 0, 0, 0);
    return { from: from.toISOString(), to: new Date(+last - 1).toISOString() };
  });
}

export interface PeriodValue {
  cost: number | null;
  fallback: boolean;
  tokens: number;
  modelCalls: number;
  callCoverage: boolean;
}

export interface PeriodContributor {
  id: string;
  label: string;
  values: Pair<PeriodValue>;
}

export interface PeriodGroup extends PeriodContributor {
  sessions: Map<string, PeriodContributor>;
}

export interface CurrencyComparison {
  currency: string;
  values: Pair<PeriodValue>;
  projects: Map<string, PeriodGroup>;
  models: Map<string, PeriodGroup>;
}

export interface PeriodProject { key: string; label: string; sessionIds: string[] }

const emptyValue = (): PeriodValue => ({ cost: 0, fallback: false, tokens: 0, modelCalls: 0, callCoverage: true });
const emptyPair = (): Pair<PeriodValue> => [emptyValue(), emptyValue()];

function accumulate(into: PeriodValue, value: PeriodValue) {
  into.cost = into.cost === null || value.cost === null ? null : into.cost + value.cost;
  into.fallback ||= value.fallback;
  into.tokens += value.tokens;
  into.modelCalls += value.modelCalls;
  into.callCoverage &&= value.callCoverage;
}

function addContributor(groups: Map<string, PeriodGroup>, id: string, label: string, session: SessionSummary, side: PeriodSide, value: PeriodValue) {
  const group = groups.get(id) ?? { id, label, values: emptyPair(), sessions: new Map() };
  groups.set(id, group);
  const sessionId = session.storage_id;
  const row = group.sessions.get(sessionId) ?? { id: sessionId, label: sessionName(session), values: emptyPair() };
  group.sessions.set(sessionId, row);
  accumulate(group.values[side], value);
  accumulate(row.values[side], value);
}

export function costDifference(values: Pair<PeriodValue>): number | null {
  const [a, b] = values;
  return a.cost === null || b.cost === null ? null : b.cost - a.cost;
}

export function orderContributors<T extends PeriodContributor>(records: Iterable<T>): T[] {
  const magnitude = ({ values }: PeriodContributor) => {
    const delta = costDifference(values);
    return delta === null ? -1 : Math.abs(delta);
  };
  return [...records].sort((a, b) => magnitude(b) - magnitude(a) || a.label.localeCompare(b.label));
}

/** Aggregate amounts already priced by Rust. Each session/model amount includes all service tiers. */
export function comparePeriods(sessions: SessionSummary[], ranges: Pair<RangeMap>, projects: PeriodProject[], rateCard: RateCard): CurrencyComparison[] {
  const sessionById = new Map(sessions.map((session) => [session.storage_id, session]));
  const projectById = new Map(projects.flatMap((project) => project.sessionIds.map((id) => [id, project] as const)));
  const comparisons = new Map<string, CurrencyComparison>();
  for (const side of [0, 1] as const) {
    for (const [id, range] of Object.entries(ranges[side])) {
      const session = sessionById.get(id);
      if (!session || !hasVerifiedTokens(range.tokens)) throw new Error('Some range totals could not be verified.');
      const tokens = range.tokens.total_tokens;
      const hasUsage = Object.values(range.tokens).some((amount) => amount > 0);
      if (!hasUsage && range.tool_metrics.calls === 0) continue;

      const pricing = primarySurfaces(range.pricing);
      const surface = usesApiPricing(session, rateCard) ? pricing.api : pricing.plan;
      const currency = displayCurrency(session, rateCard, range.pricing);
      const comparison = comparisons.get(currency) ?? { currency, values: emptyPair(), projects: new Map(), models: new Map() };
      comparisons.set(currency, comparison);

      const modelTokens = new Map<string, number>();
      const attributed = zeroTotals();
      for (const bucket of range.buckets) {
        addTotals(attributed, bucket.tokens);
        modelTokens.set(bucket.model, (modelTokens.get(bucket.model) ?? 0) + bucket.tokens.total_tokens);
      }
      const priced = new Map(surface?.by_model.map((model) => [model.model, model]));
      const missing = new Set(surface?.missing_models);
      const unpriced = new Set(surface?.unpriced_models);
      const models = emptyValue();
      for (const [model, modelTotal] of modelTokens) {
        const price = priced.get(model);
        const available = price && !price.unpriced && price.basis !== 'unavailable' && !unpriced.has(model) && Number.isFinite(price.cost);
        const value = { ...emptyValue(), cost: available ? price.cost : null, tokens: modelTotal,
          fallback: available ? price.basis === 'fallback' || missing.has(model) : false };
        accumulate(models, value);
        addContributor(comparison.models, `${session.harness}:${model}`, model, session, side, value);
      }
      if ((Object.keys(attributed) as (keyof typeof attributed)[]).some((key) => attributed[key] !== range.tokens[key])) {
        const value = { ...emptyValue(), cost: null, tokens: Math.max(0, tokens - attributed.total_tokens) };
        accumulate(models, value);
        addContributor(comparison.models, '', 'Unattributed model', session, side, value);
      }
      const value: PeriodValue = {
        ...models, tokens,
        cost: !hasUsage ? 0 : priced.size > 0 ? models.cost : null,
        modelCalls: range.recorded_model_calls ?? 0,
        callCoverage: range.recorded_model_calls !== undefined && range.recorded_model_calls !== null,
      };
      accumulate(comparison.values[side], value);
      const project = projectById.get(id);
      addContributor(comparison.projects, project?.key ?? '', project?.label ?? 'No project assigned', session, side, value);
    }
  }
  return [...comparisons.values()].sort((a, b) => a.currency.localeCompare(b.currency));
}
