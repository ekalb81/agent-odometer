import { fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import RepeatedPrompts from './RepeatedPrompts.svelte';
import type { RepeatedPromptsReport } from '../lib/types';

const mocks = vi.hoisted(() => ({ scan: vi.fn(), copy: vi.fn(), transcript: vi.fn(), bookmarks: vi.fn() }));
vi.mock('../lib/ipc', () => ({
  getRepeatedPrompts: mocks.scan,
  getTranscriptPage: mocks.transcript,
  getRecordBookmarks: mocks.bookmarks,
  editRecordBookmark: vi.fn(),
}));
vi.mock('../lib/stores/organization.svelte', () => ({ organizationStore: {} }));

const props = {
  projects: [{ key: 'repo:a', label: 'Project A' }, { key: 'repo:b', label: 'Project B' }],
  projectLoaded: true,
  projectError: null,
  projectRevision: 0,
  provider: 'codex',
};
const example = '  Check the 🧪 results.  ';
const report: RepeatedPromptsReport = {
  groups: [{ text: example, occurrences: 3, sessions: 2, session_id: 'codex:thread:example', record_id: 'source:0:123' }],
  repeated_groups: 1,
  coverage: { project_sessions: 3, complete_sessions: 2, unavailable_sessions: 1, partial_sessions: 0, unscanned_sessions: 0, scope_complete: true, limit_reached: false },
};

beforeEach(() => {
  mocks.scan.mockReset().mockResolvedValue(report);
  mocks.copy.mockReset().mockResolvedValue(undefined);
  mocks.transcript.mockReset().mockResolvedValue({ availability: 'available', issues: [], records: [], next_cursor: null, source_complete: true });
  mocks.bookmarks.mockReset().mockResolvedValue({ bookmarks: [] });
  Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
    configurable: true, value: function (this: HTMLDialogElement) { this.setAttribute('open', ''); },
  });
});

it('requires a project and explicit scan, copy, and source actions', async () => {
  const user = userEvent.setup();
  Object.defineProperty(navigator.clipboard, 'writeText', { configurable: true, value: mocks.copy });
  render(RepeatedPrompts, props);
  expect(mocks.scan).not.toHaveBeenCalled();
  await user.click(screen.getByText('Repeated prompts'));
  const scan = screen.getByRole('button', { name: 'Scan prompts' });
  expect(scan).toBeDisabled();
  await user.selectOptions(screen.getByLabelText('Project'), 'repo:a');
  expect(mocks.scan).not.toHaveBeenCalled();
  await user.click(scan);
  expect(mocks.scan).toHaveBeenCalledWith({ project_key: 'repo:a', provider: 'codex' });
  expect(await screen.findByLabelText('Original prompt example')).toHaveValue(example);
  expect(screen.getByText('3 occurrences · 2 sessions')).toBeInTheDocument();
  expect(screen.getByText('Partial coverage.')).toBeInTheDocument();
  expect(mocks.copy).not.toHaveBeenCalled();
  expect(mocks.transcript).not.toHaveBeenCalled();
  await user.click(screen.getByRole('button', { name: 'Copy prompt' }));
  expect(mocks.copy).toHaveBeenCalledWith(example);
  await user.click(screen.getByRole('button', { name: 'Open source record' }));
  expect(mocks.transcript).toHaveBeenCalledWith(expect.objectContaining({
    session_id: 'codex:thread:example', record_id: 'source:0:123',
  }));
});

it('discards in-flight prompt text when the project selection changes', async () => {
  let finish!: (value: RepeatedPromptsReport) => void;
  mocks.scan.mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
  const user = userEvent.setup();
  render(RepeatedPrompts, props);
  await user.click(screen.getByText('Repeated prompts'));
  const selector = screen.getByLabelText('Project');
  await user.selectOptions(selector, 'repo:a');
  const scan = screen.getByRole('button', { name: 'Scan prompts' });
  await user.click(scan);
  await user.selectOptions(selector, 'repo:b');
  finish(report);
  await waitFor(() => expect(scan).toBeEnabled());
  expect(screen.queryByLabelText('Original prompt example')).not.toBeInTheDocument();
  await user.click(scan);
  const shown = await screen.findByLabelText('Original prompt example');
  expect(shown).toBeInTheDocument();
  const details = shown.closest('details')!;
  details.open = false;
  await fireEvent(details, new Event('toggle'));
  expect(screen.queryByLabelText('Original prompt example')).not.toBeInTheDocument();
});
