import { render, screen, waitFor } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import TranscriptInspector from './TranscriptInspector.svelte';
import { organizationStore } from '../lib/stores/organization.svelte';
import type { TranscriptCursor, TranscriptPage, TranscriptRecord } from '../lib/types';
const mocks = vi.hoisted(() => ({ getTranscriptPage: vi.fn(), getRecordBookmarks: vi.fn(), editRecordBookmark: vi.fn(), findTranscriptTool: vi.fn(), findTranscriptChild: vi.fn() }));
vi.mock('../lib/ipc', () => mocks);
const cursor: TranscriptCursor = { session_id: 'session-a', source_id: 'source', generation: 'g', offset: 100, record_start: 100, partial: false };
const source = { source_id: cursor.source_id, generation: cursor.generation };
const call: TranscriptRecord = { id: 'source:call', byte_offset: 0, byte_length: 90, raw_json: '{"synthetic":"call"}', kind: 'response_item', message_id: null, issue: null, presentation: { role: 'assistant', timestamp: null, blocks: [{ kind: 'tool_call', name: 'Read', call_id: 'call-1', text: 'synthetic.rs', edit: null }] } };
const output: TranscriptRecord = { ...call, id: 'source:result', byte_offset: 100, presentation: { role: 'tool', timestamp: null, blocks: [{ kind: 'tool_result', name: null, call_id: 'call-1', text: 'line one\nline two', edit: null }] } };
function page(records: TranscriptRecord[], next = false): TranscriptPage { return { provider: 'codex', source, availability: 'available', issues: [], records, next_cursor: next ? cursor : null, source_complete: !next }; }
beforeEach(() => {
  vi.resetAllMocks();
  organizationStore.invalidate('reset');
  mocks.getRecordBookmarks.mockImplementation(async key => ({ identity: { session_key: key, fingerprint: 'lineage', anchor: '' }, bookmarks: [], recovery_backup_unrestored: false }));
  mocks.editRecordBookmark.mockImplementation(async edit => ({ ...edit, revision: edit.revision + 1 }));
  Object.defineProperty(HTMLDialogElement.prototype, 'showModal', { configurable: true, value: function(this: HTMLDialogElement) { this.setAttribute('open', ''); } });
});
it('bookmarks a record across pages and opens the exact anchor with keyboard navigation', async () => {
  mocks.getTranscriptPage.mockImplementation(async request => request.cursor ? page([output]) : page([call], true));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Bookmark record' }));
  await screen.findByRole('button', { name: 'Remove record bookmark' });
  expect(mocks.editRecordBookmark).toHaveBeenCalledWith({ identity: { session_key: 'session-a', fingerprint: 'lineage', anchor: call.id }, revision: 0, bookmarked: true });
  await userEvent.click(screen.getByRole('button', { name: 'Next page' }));
  await screen.findByRole('button', { name: 'Expand tool' });
  await userEvent.click(screen.getByText('Record bookmarks (1)'));
  const open = screen.getByRole('button', { name: 'Open bookmarked record 1' });
  open.focus(); await userEvent.keyboard('{Enter}');
  await waitFor(() => expect(mocks.getTranscriptPage).toHaveBeenLastCalledWith(expect.objectContaining({ record_id: call.id, cursor: null })));
  await waitFor(() => expect(document.getElementById(`transcript-${call.id}`)).toHaveFocus());
  expect(screen.getByRole('button', { name: 'Collapse assistant' })).toBeInTheDocument();
});
it('keeps a missing bookmark target honest and permits removing it without source content', async () => {
  const bookmark = { identity: { session_key: 'session-a', fingerprint: 'lineage', anchor: call.id }, revision: 3, bookmarked: true };
  mocks.getRecordBookmarks.mockResolvedValue({ identity: { ...bookmark.identity, anchor: '' }, bookmarks: [bookmark], recovery_backup_unrestored: false });
  mocks.getTranscriptPage.mockResolvedValue({ ...page([]), availability: 'missing', issues: ['source_missing'], source_complete: false });
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByText('Record bookmarks (1)'));
  await userEvent.click(screen.getByRole('button', { name: 'Open bookmarked record 1' }));
  await screen.findByText(/Transcript missing/);
  expect(screen.queryByText('synthetic.rs')).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole('button', { name: 'Remove bookmark 1' }));
  await screen.findByText('No bookmarked records.');
  expect(mocks.editRecordBookmark).toHaveBeenCalledWith({ ...bookmark, bookmarked: false });
});
it('labels unavailable private metadata and refuses adds instead of inventing an empty bookmark list', async () => {
  mocks.getRecordBookmarks.mockRejectedValue(new Error('History still preparing'));
  mocks.getTranscriptPage.mockResolvedValue(page([call]));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await screen.findByRole('alert');
  expect(screen.getByText('Record bookmarks (unavailable)')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Bookmark record' })).toBeDisabled();
  expect(screen.queryByText('No bookmarked records.')).not.toBeInTheDocument();
});
it('retains a removed anchor revision so re-bookmarking after reopening is valid', async () => {
  const identity = { session_key: 'session-a', fingerprint: 'lineage', anchor: call.id };
  mocks.getRecordBookmarks.mockResolvedValue({ identity: { ...identity, anchor: '' }, bookmarks: [{ identity, revision: 2, bookmarked: false }], recovery_backup_unrestored: false });
  mocks.getTranscriptPage.mockResolvedValue(page([call]));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Bookmark record' }));
  await screen.findByRole('button', { name: 'Remove record bookmark' });
  expect(mocks.editRecordBookmark).toHaveBeenCalledWith({ identity, revision: 2, bookmarked: true });
});
it('discards a delayed bookmark success after history invalidation and replacement', async () => {
  let finish!: (value: unknown) => void;
  mocks.getTranscriptPage.mockResolvedValue(page([call]));
  mocks.editRecordBookmark.mockReturnValue(new Promise(resolve => { finish = resolve; }));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Bookmark record' }));
  mocks.getRecordBookmarks.mockResolvedValue({ identity: { session_key: 'session-a', fingerprint: 'replacement', anchor: '' }, bookmarks: [], recovery_backup_unrestored: false });
  organizationStore.invalidate('History purged');
  await waitFor(() => expect(mocks.getRecordBookmarks).toHaveBeenCalledTimes(2));
  finish({ identity: { session_key: 'session-a', fingerprint: 'lineage', anchor: call.id }, revision: 1, bookmarked: true });
  await waitFor(() => expect(screen.getByText('Record bookmarks (0)')).toBeInTheDocument());
  expect(screen.queryByRole('button', { name: 'Remove record bookmark' })).not.toBeInTheDocument();
});
it('finds a tool result on unopened pages and lands on its exact block', async () => {
  mocks.getTranscriptPage.mockImplementation(async request => request.record_id === output.id ? page([output]) : page([call], true));
  mocks.findTranscriptTool.mockResolvedValueOnce({
    status: 'scanned', calls: [{ record_id: call.id, block_index: 0 }], results: [], next_offset: 2,
  }).mockResolvedValueOnce({
    status: 'scanned', calls: [], results: [{ record_id: output.id, block_index: 0 }], next_offset: null,
  });
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand assistant' }));
  await userEvent.click(screen.getByRole('button', { name: 'Find tool result' }));
  await screen.findByRole('button', { name: 'Collapse tool' });
  expect(mocks.findTranscriptTool).toHaveBeenNthCalledWith(2, { session_id: 'session-a', source, call_id: 'call-1', offset: 2 });
  expect(mocks.getTranscriptPage).toHaveBeenLastCalledWith(expect.objectContaining({ record_id: output.id, cursor: null, expected_source: source }));
  expect(document.getElementById('transcript-' + output.id + '-block-0')).toHaveFocus();
  await userEvent.click(screen.getByRole('button', { name: 'Previous page' }));
  await screen.findByRole('button', { name: 'Expand assistant' });
  await userEvent.click(screen.getByRole('button', { name: 'Return to selected record' }));
  await screen.findByRole('button', { name: 'Collapse tool' });
});

it('reports duplicate IDs across batches instead of navigating to the first match', async () => {
  mocks.getTranscriptPage.mockResolvedValue(page([call]));
  mocks.findTranscriptTool.mockResolvedValueOnce({
    status: 'scanned', calls: [{ record_id: call.id, block_index: 0 }], results: [], next_offset: 2,
  }).mockResolvedValueOnce({
    status: 'scanned', calls: [{ record_id: 'source:duplicate-call', block_index: 0 }], results: [{ record_id: output.id, block_index: 0 }], next_offset: null,
  });
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand assistant' }));
  await userEvent.click(screen.getByRole('button', { name: 'Find tool result' }));
  await screen.findByText(/ambiguous matches/);
  expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(1);
});

it('cancels lookup before starting the next batch', async () => {
  let completeBatch!: (value: unknown) => void;
  mocks.getTranscriptPage.mockResolvedValue(page([call]));
  mocks.findTranscriptTool.mockReturnValue(new Promise(resolve => { completeBatch = resolve; }));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand assistant' }));
  await userEvent.click(screen.getByRole('button', { name: 'Find tool result' }));
  await userEvent.click(await screen.findByRole('button', { name: 'Cancel lookup' }));
  completeBatch({ status: 'scanned', calls: [], results: [], next_offset: 2 });
  await waitFor(() => expect(screen.getByRole('button', { name: 'Find tool result' })).toBeEnabled());
  expect(mocks.findTranscriptTool).toHaveBeenCalledTimes(1);
  expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(1);
});

it('opens only a resolved spawn child and returns to the exact parent record', async () => {
  const spawn: TranscriptRecord = {
    ...call, id: 'source:spawn', kind: 'event_msg',
    presentation: { role: null, timestamp: null, blocks: [{ kind: 'agent_spawn', name: null, call_id: null, text: '', edit: null }] },
  };
  const childSource = { source_id: 'child-source', generation: 'another-generation' };
  mocks.getTranscriptPage.mockImplementation(async request => request.session_id === 'child'
    ? { ...page([output]), source: childSource }
    : page([spawn]));
  mocks.findTranscriptChild.mockResolvedValueOnce({ status: 'pending' })
    .mockResolvedValueOnce({ status: 'found', session_id: 'child', source: childSource });
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand event_msg' }));
  await userEvent.click(screen.getByRole('button', { name: 'Open spawned agent transcript' }));
  await screen.findByText(/Session discovery is still running/);
  expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(1);
  await userEvent.click(screen.getByRole('button', { name: 'Open spawned agent transcript' }));
  await screen.findByText('Spawned agent transcript');
  expect(mocks.findTranscriptChild).toHaveBeenLastCalledWith({ session_id: 'session-a', source, record_id: spawn.id });
  expect(mocks.getTranscriptPage).toHaveBeenLastCalledWith(expect.objectContaining({ session_id: 'child', expected_source: childSource }));
  await userEvent.click(screen.getByRole('button', { name: 'Return to parent transcript' }));
  await screen.findByRole('button', { name: 'Collapse event_msg' });
  expect(mocks.getTranscriptPage).toHaveBeenLastCalledWith(expect.objectContaining({ session_id: 'session-a', record_id: spawn.id, expected_source: source }));
});
it('discards a delayed response after switching sessions', async () => {
  let resolveFirst!: (value: TranscriptPage) => void;
  mocks.getTranscriptPage.mockReturnValueOnce(new Promise(resolve => { resolveFirst = resolve; })).mockResolvedValue(page([output]));
  const view = render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await waitFor(() => expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(1));
  await view.rerender({ sessionId: 'session-b', onclose: vi.fn() });
  await screen.findByRole('button', { name: 'Expand tool' });
  resolveFirst(page([call]));
  await waitFor(() => expect(screen.queryByRole('button', { name: 'Expand assistant' })).not.toBeInTheDocument());
});
it('discards previously opened bodies and anchors immediately while a different session loads', async () => {
  let resolveNext!: (value: TranscriptPage) => void;
  mocks.getTranscriptPage.mockResolvedValueOnce(page([call])).mockReturnValueOnce(new Promise(resolve => { resolveNext = resolve; }));
  const view = render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand assistant' }));
  await userEvent.click(screen.getByRole('button', { name: 'Select anchor' }));
  expect(screen.getByText('synthetic.rs')).toBeInTheDocument();
  expect(screen.getByLabelText('Record anchor')).toHaveValue(call.id);
  await view.rerender({ sessionId: 'session-b', onclose: vi.fn() });
  await waitFor(() => expect(mocks.getTranscriptPage).toHaveBeenCalledTimes(2));
  expect(screen.queryByText('synthetic.rs')).not.toBeInTheDocument();
  expect(screen.queryByText(call.id)).not.toBeInTheDocument();
  expect(screen.getByLabelText('Record anchor')).toHaveValue('');
  resolveNext(page([output]));
  await screen.findByRole('button', { name: 'Expand tool' });
});
it.each(['__proto__', 'constructor'])('looks up literal provider call ID %s', async (call_id) => {
  const withId = (record: TranscriptRecord): TranscriptRecord => ({ ...record, presentation: { ...record.presentation!, blocks: record.presentation!.blocks.map(block => ({ ...block, call_id })) } });
  mocks.getTranscriptPage.mockResolvedValue(page([withId(call), withId(output)]));
  mocks.findTranscriptTool.mockResolvedValue({
    status: 'scanned', calls: [{ record_id: call.id, block_index: 0 }], results: [{ record_id: output.id, block_index: 0 }], next_offset: null,
  });
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand tool' }));
  await userEvent.click(screen.getByRole('button', { name: 'Find tool call' }));
  await waitFor(() => expect(mocks.getTranscriptPage).toHaveBeenLastCalledWith(expect.objectContaining({ record_id: call.id })));
  expect(mocks.findTranscriptTool).toHaveBeenCalledWith(expect.objectContaining({ call_id }));
});
it('renders omitted payloads honestly and escapes explicitly opened raw content', async () => {
  const record = { ...call, id: 'source:unsafe', raw_json: '<script>window.secret=1</script>', presentation: null };
  mocks.getTranscriptPage.mockResolvedValue({ ...page([{ ...output, id: 'source:omitted', raw_json: null, presentation: null, issue: 'record_too_large' }, record]), availability: 'partial', source_complete: false, issues: ['incomplete_tail'] });
  const { container } = render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await screen.findByText('record too large · payload unavailable');
  expect(screen.getByText(/This transcript view is partial/)).toBeInTheDocument();
  await userEvent.click(screen.getAllByRole('button', { name: 'Expand response_item' })[1]);
  await userEvent.click(screen.getByText('Raw source record'));
  expect(screen.getByText('<script>window.secret=1</script>')).toBeInTheDocument();
  expect(container.querySelector('script')).toBeNull();
});
it('keeps missing-source content unavailable and exposes a direct anchor request', async () => {
  mocks.getTranscriptPage.mockResolvedValue({ ...page([]), availability: 'missing', issues: ['source_missing'], source_complete: false });
  render(TranscriptInspector, { sessionId: 'session-a', recordId: 'source:call', onclose: vi.fn() });
  await screen.findByText(/Transcript missing/);
  expect(mocks.getTranscriptPage).toHaveBeenCalledWith(expect.objectContaining({ record_id: 'source:call' }));
  expect(screen.getByRole('button', { name: 'Next page' })).toBeDisabled();
});
it('does not label a provider-recorded empty output as an absent payload', async () => {
  const empty = { ...output, raw_json: '{"output":""}', presentation: { ...output.presentation!, blocks: output.presentation!.blocks.map(block => ({ ...block, text: '' })) } };
  mocks.getTranscriptPage.mockResolvedValue(page([empty]));
  render(TranscriptInspector, { sessionId: 'session-a', onclose: vi.fn() });
  await userEvent.click(await screen.findByRole('button', { name: 'Expand tool' }));
  expect(screen.queryByText('Payload not recorded')).not.toBeInTheDocument();
  expect(screen.getByText(/Inspect the raw source record for recorded fields/)).toBeInTheDocument();
  await userEvent.click(screen.getByText('Raw source record'));
  expect(screen.getByText('{"output":""}')).toBeInTheDocument();
});
