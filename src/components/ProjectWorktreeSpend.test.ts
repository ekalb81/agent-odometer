import { render, screen, waitFor } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { expect, it, vi } from 'vitest';
import { historyStore } from '../lib/stores/history.svelte';
import { scanStore } from '../lib/stores/scan.svelte';
import type { ProjectWorktreeSpend as Report, WorktreeSpendRow } from '../lib/types';
import ProjectWorktreeSpend from './ProjectWorktreeSpend.svelte';

const query = vi.hoisted(() => vi.fn());
vi.mock('../lib/ipc', () => ({ getProjectWorktreeSpend: query }));

const tokens = {
  input_tokens: 3, cached_input_tokens: 1, cache_creation_input_tokens: 0,
  output_tokens: 2, reasoning_output_tokens: 0, total_tokens: 5,
};
const row: WorktreeSpendRow = {
  evidence: 'before_first_branch', branch: null, cwd: '/synthetic/checkout',
  harness: 'claude_code', sessions: 1, tokens,
  plan: { amount: 1, currency: 'USD', partial: false, estimated: false }, api: null,
};
const report: Report = { sessions: 1, retained_sessions: 1, rows: [row], totals: [row] };

it('queries only the selected project and replaces the branch report on a scope change', async () => {
  const user = userEvent.setup();
  const from = '2026-07-21T00:00:00Z';
  const to = '2026-07-21T23:59:59.999Z';
  const firstScope = ['claude_code:session:synthetic'];
  const nextScope = ['claude_code:session:other'];
  const props = { active: true, from, to, projectLoaded: true, projectError: null,
    projects: [{ key: 'example', label: 'Example', sessionIds: firstScope }] };
  scanStore.set({ ...scanStore.status, complete: true });
  historyStore.set({ ...historyStore.status, status: 'ready', coverage_complete: false });
  query.mockResolvedValueOnce(report);
  const view = render(ProjectWorktreeSpend, props);
  expect(query).not.toHaveBeenCalled();
  await user.click(screen.getByText('Project branch & worktree spend'));
  await user.selectOptions(screen.getByLabelText('Project'), 'example');
  expect(await screen.findByText('Before first observed branch')).toBeInTheDocument();
  expect(screen.getByText('1 distinct session · 1 retained')).toBeInTheDocument();
  expect(screen.getByText('History coverage is partial. Totals reflect recorded usage.')).toBeInTheDocument();
  expect(query).toHaveBeenLastCalledWith(firstScope, { from, to }, 'branch_and_directory');

  let resolveStale!: (report: Report) => void;
  query.mockImplementationOnce(() => new Promise<Report>((resolve) => { resolveStale = resolve; }));
  await user.selectOptions(screen.getByLabelText('Group by'), 'branch');
  await waitFor(() => expect(query).toHaveBeenLastCalledWith(firstScope, { from, to }, 'branch'));
  expect(screen.queryByText('Before first observed branch')).toBeNull();

  query.mockResolvedValueOnce({ sessions: 0, retained_sessions: 0, rows: [], totals: [] });
  await view.rerender({ ...props, projects: [{ key: 'example', label: 'Example', sessionIds: nextScope }] });
  expect(await screen.findByText('No token usage recorded for this project in the selected scope.')).toBeInTheDocument();
  expect(query).toHaveBeenLastCalledWith(nextScope, { from, to }, 'branch');
  resolveStale(report);
  await waitFor(() => expect(screen.queryByText('Before first observed branch')).toBeNull());
});
