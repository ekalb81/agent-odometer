import { fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import { periodBounds } from '../lib/periodComparison';
import { historyStore } from '../lib/stores/history.svelte';
import { rates } from '../lib/stores/rates';
import type { RangeTotals, RateCard, SessionSummary } from '../lib/types';
import PeriodComparison from './PeriodComparison.svelte';

const { query } = vi.hoisted(() => ({ query: vi.fn() }));
vi.mock('../lib/ipc', () => ({ compareUsagePeriods: query }));
vi.mock('../lib/stores/scan.svelte', () => ({ scanStore: { status: { complete: true } } }));

const claude = { storage_id: 'claude_code:session', harness: 'claude_code', thread_name: 'Claude investigation' } as SessionSummary;
const codex = { storage_id: 'codex:session', harness: 'codex', thread_name: 'Codex investigation' } as SessionSummary;
const rateCard = { version: 1, currency: 'credits', currencies: { claude_code: 'USD' }, api_models: {} } as unknown as RateCard;

function pricedRange(cost: number, recorded_model_calls?: number, missingPrice = false): RangeTotals {
  const bucket = { input_tokens: 10, cached_input_tokens: 0, cache_creation_input_tokens: 0,
    output_tokens: 4, reasoning_output_tokens: 0, total_tokens: 14 };
  return {
    tokens: { ...bucket, input_tokens: 20, output_tokens: 8, total_tokens: 28 },
    buckets: [{ model: 'synthetic-model', service_tier: null, tokens: bucket }, { model: 'synthetic-model', service_tier: 'fast', tokens: bucket }],
    tool_metrics: { calls: 0 } as RangeTotals['tool_metrics'], tool_metrics_by_model: {}, optimization_findings_count: 0,
    recorded_model_calls,
    pricing: { api: null, plan: { total: cost,
      by_model: [{ model: 'synthetic-model', cost, basis: missingPrice ? 'unavailable' : 'direct', unpriced: missingPrice }],
      missing_models: [], unpriced_models: missingPrice ? ['synthetic-model'] : [] } },
  };
}

beforeEach(() => {
  rates.set(rateCard);
  historyStore.set({ status: 'ready', coverage_complete: true, step: null, step_index: null, step_total: null,
    items_done: null, items_total: null, elapsed_ms: null });
  query.mockReset().mockResolvedValue([
    { [claude.storage_id]: pricedRange(2, 4), [codex.storage_id]: pricedRange(10) },
    { [claude.storage_id]: pricedRange(3, 3), [codex.storage_id]: pricedRange(0, undefined, true) },
  ]);
});

it('compares chosen range bounds, isolates currencies, and opens the actual contributing session', async () => {
  const onReview = vi.fn();
  const ids = [claude.storage_id, codex.storage_id];
  render(PeriodComparison, { active: true, sessionIds: ids, sessions: [claude, codex],
    projects: [{ key: 'merged', label: 'Merged project', sessionIds: ids }], projectLoaded: true, projectError: null, onReview });
  await fireEvent.click(screen.getByText('Compare periods', { selector: 'summary' }));
  const input = async (label: string, value: string) => fireEvent.input(await screen.findByLabelText(label), { target: { value } });
  await input('Period A start', '2026-03-07');
  await input('Period A end', '2026-03-08');
  await input('Period B start', '2026-03-08');
  await input('Period B end', '2026-03-20');
  await fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
  const expected = periodBounds({ startA: '2026-03-07', endA: '2026-03-08', startB: '2026-03-08', endB: '2026-03-20' });
  await waitFor(() => expect(query).toHaveBeenLastCalledWith(expected, ids));
  const usd = within(await screen.findByRole('region', { name: 'Period comparison in USD' }));
  const credits = within(screen.getByRole('region', { name: 'Period comparison in credits' }));
  expect(screen.getByText(/Overlapping dates contribute to both periods/)).toBeInTheDocument();
  expect(usd.getByRole('row', { name: /Estimated cost/ })).toHaveTextContent('$2.00$3.00$1.00');
  expect(usd.getByRole('row', { name: /Cost per 100/ })).toHaveTextContent('$50.00$100.00$50.00');
  expect(credits.getByRole('row', { name: /Estimated cost/ })).toHaveTextContent('10.00 legacy creditsUnavailableUnavailable');
  expect(credits.getByRole('row', { name: /Cost per 100/ })).toHaveTextContent('UnavailableUnavailableUnavailable');
  await fireEvent.click(usd.getByRole('button', { name: 'By model' }));
  const model = usd.getByRole('button', { name: 'synthetic-model' });
  model.focus();
  await userEvent.setup({ delay: null }).keyboard('{Enter}');
  const contributors = within(usd.getByRole('table', { name: 'Contributing sessions for synthetic-model' }));
  expect(within(contributors.getByRole('row', { name: /Claude investigation/ })).getAllByRole('cell').map((cell) => cell.textContent)).toEqual(['$2.00', '$3.00', '$1.00']);
  await fireEvent.click(contributors.getByRole('button', { name: 'Claude investigation' }));
  expect(onReview).toHaveBeenCalledWith(claude.storage_id);
});

it('preserves verified tokens while refreshing a replacement rate card whose version is unchanged', async () => {
  render(PeriodComparison, { active: true, sessionIds: [claude.storage_id], sessions: [claude], projects: [], projectLoaded: true,
    projectError: null, onReview: vi.fn() });
  query.mockResolvedValue([{ [claude.storage_id]: pricedRange(2, 4) }, {}]);
  await fireEvent.click(screen.getByText('Compare periods', { selector: 'summary' }));
  const usd = within(await screen.findByRole('region', { name: 'Period comparison in USD' }));
  expect(usd.getByRole('row', { name: /Estimated cost/ })).toHaveTextContent('$2.00');
  let finish: (value: unknown) => void = () => {};
  query.mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
  rates.set({ ...rateCard });
  await waitFor(() => expect(usd.getByRole('row', { name: /Estimated cost/ })).toHaveTextContent('UnavailableUnavailableUnavailable'));
  expect(usd.getByRole('row', { name: /Recorded tokens/ })).toHaveTextContent('280-28');
  await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
  finish([{ [claude.storage_id]: pricedRange(7, 4) }, {}]);
  await waitFor(() => expect(usd.getByRole('row', { name: /Estimated cost/ })).toHaveTextContent('$7.00'));
});
