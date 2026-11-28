import { render, screen, waitFor } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import ContextExplanation from './ContextExplanation.svelte';
import type { TranscriptPage } from '../lib/types';
const mocks = vi.hoisted(() => ({ getTranscriptPage: vi.fn() }));
vi.mock('../lib/ipc', () => mocks);
const page: TranscriptPage = { provider: 'codex', availability: 'partial', issues: ['incomplete_tail'], source_complete: false, next_cursor: null, records: [{ id: 'synthetic:boundary', byte_offset: 0, byte_length: 50, raw_json: null, kind: 'compacted', message_id: null, issue: null, context_evidence: { contributors: [], compaction: true, pre_compaction_tokens: null, input_tokens: null, output_tokens: null, context_window: null, unsupported: false } }] };
beforeEach(() => {
  vi.resetAllMocks();
  Object.defineProperty(HTMLDialogElement.prototype, 'showModal', { configurable: true, value: function(this: HTMLDialogElement) { this.setAttribute('open', ''); } });
});
it('labels partial evidence and compaction without fabricating token attribution, and opens the exact anchor', async () => {
  mocks.getTranscriptPage.mockResolvedValue(page);
  const oninspect = vi.fn();
  render(ContextExplanation, { sessionId: 'codex:synthetic', onclose: vi.fn(), oninspect });
  await screen.findByText('Recorded compaction boundary');
  expect(screen.getByText(/Partial history/)).toBeInTheDocument();
  expect(screen.getByText(/pre-compaction tokens: unavailable/)).toBeInTheDocument();
  expect(screen.getByText(/Source gaps: incomplete tail/)).toBeInTheDocument();
  expect(screen.getByText(/does not estimate token shares/)).toBeInTheDocument();
  await userEvent.click(screen.getByRole('button', { name: 'Inspect source record' }));
  expect(oninspect).toHaveBeenCalledWith('synthetic:boundary');
  expect(mocks.getTranscriptPage).toHaveBeenCalledWith(expect.objectContaining({ max_records: 25, max_bytes: 131_072 }));
});
it('clears old evidence while switching sessions and rejects superseded results', async () => {
  let resolve!: (value: TranscriptPage) => void;
  mocks.getTranscriptPage.mockResolvedValueOnce(page).mockReturnValueOnce(new Promise(done => { resolve = done; }));
  const view = render(ContextExplanation, { sessionId: 'codex:first', onclose: vi.fn(), oninspect: vi.fn() });
  await screen.findByText('Recorded compaction boundary');
  await view.rerender({ sessionId: 'codex:second', onclose: vi.fn(), oninspect: vi.fn() });
  await waitFor(() => expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(2));
  expect(screen.queryByText('synthetic:boundary')).not.toBeInTheDocument();
  resolve({ ...page, records: [], availability: 'missing', issues: ['source_missing'] });
  await screen.findByText(/No source evidence available/);
  expect(screen.queryByText('Recorded compaction boundary')).not.toBeInTheDocument();
});
it('reports read failure without presenting previous evidence as current', async () => {
  mocks.getTranscriptPage.mockRejectedValue(new Error('synthetic failure'));
  render(ContextExplanation, { sessionId: 'codex:synthetic', onclose: vi.fn(), oninspect: vi.fn() });
  await screen.findByRole('alert');
  expect(screen.queryByText(/Coverage:/)).not.toBeInTheDocument();
});

it('shows only reported Claude cache-miss reasons on the current page and links to their source', async () => {
  const evidence = page.records[0].context_evidence!;
  const record = {
    ...page.records[0], id: 'synthetic:cache-miss', kind: 'assistant', message_id: 'response-1',
    context_evidence: { ...evidence, compaction: false, claude_cache_miss: { reason: 'tools_changed' as const, missed_input_tokens: 321 } },
  };
  const unavailable = {
    ...record, id: 'synthetic:unavailable', message_id: 'response-2',
    context_evidence: { ...record.context_evidence, claude_cache_miss: { reason: 'unavailable' as const, missed_input_tokens: null } },
  };
  const cursor = { session_id: 'claude_code:session:synthetic', source_id: 'source', generation: 'generation', offset: 92, record_start: 92, partial: false };
  mocks.getTranscriptPage
    .mockResolvedValueOnce({ ...page, provider: 'claude_code', next_cursor: cursor, records: [record, { ...record, id: 'synthetic:repeated' }, unavailable] })
    .mockResolvedValueOnce({ ...page, provider: 'claude_code', records: [] });
  const oninspect = vi.fn();
  render(ContextExplanation, { sessionId: cursor.session_id, onclose: vi.fn(), oninspect });
  await screen.findByRole('heading', { name: 'Claude cache-miss reasons' });
  expect(screen.getAllByText('Tools changed')).toHaveLength(1);
  expect(screen.getByText(/321 missed input tokens/)).toBeInTheDocument();
  expect(screen.getByText('Reason unavailable')).toBeInTheDocument();
  await userEvent.click(screen.getAllByRole('button', { name: 'Inspect cache-miss record' })[0]);
  expect(oninspect).toHaveBeenCalledWith('synthetic:cache-miss');
  await userEvent.click(screen.getByRole('button', { name: 'Next evidence page' }));
  expect(await screen.findByText('No cache-miss diagnostic reported on this page.')).toBeInTheDocument();
  expect(screen.queryByText('Tools changed')).not.toBeInTheDocument();
});
