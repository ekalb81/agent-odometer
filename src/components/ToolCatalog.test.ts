import { render, screen, within } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { expect, it } from 'vitest';
import type { ToolObservation } from '../lib/types';
import ToolCatalog from './ToolCatalog.svelte';

const observed = (call_id: string, name: string, namespace?: string): ToolObservation => ({
  call_id, name, namespace, timestamp: '2026-08-15T12:00:00Z', harness: 'codex', kind: 'other',
  model: null, turn_id: null, providers: [], effective_tools: [], target: null, origin: 'core',
  outcome: 'success', duration_ms: null, output_bytes: 0,
});

it('compares reported and called tools by their exact qualified names', async () => {
  render(ToolCatalog, {
    catalog: {
      sources: ['codex_additional_tools'], limited: false,
      offers: { 'fixture/Read': 'deferred', 'fixture/Patch': 'eager', Listed: 'unknown' },
    },
    observations: [
      observed('1', 'Read', 'fixture'),
      observed('2', 'Read', 'fixture'),
      observed('3', 'Read'),
      observed('4', 'unknown'),
    ],
  });
  await userEvent.click(screen.getByText('Tool catalog and calls'));
  expect(screen.getByText(/Partial coverage/)).toBeInTheDocument();
  expect(await screen.findByText(/3 distinct tools reported. 1 of those had an observed call./)).toBeInTheDocument();
  expect(screen.getByText(/2 distinct tools had an observed named call/)).toBeInTheDocument();
  const read = screen.getByRole('row', { name: 'fixture/Read Deferred 2' });
  expect(within(read).getByRole('cell', { name: 'Deferred' })).toBeInTheDocument();
  expect(screen.getByRole('row', { name: 'Read Unreported 1' })).toBeInTheDocument();
  expect(screen.getByRole('row', { name: 'fixture/Patch Eager 0' })).toBeInTheDocument();
});

it('shows recorded calls with unknown catalog coverage', async () => {
  render(ToolCatalog, { observations: [observed('1', 'Read')] });
  await userEvent.click(screen.getByText('Tool catalog and calls'));
  expect(screen.getByText(/Coverage unknown/)).toBeInTheDocument();
  expect(await screen.findByText('This session has no recorded catalog evidence.')).toBeInTheDocument();
  expect(screen.getByRole('row', { name: 'Read Unreported 1' })).toBeInTheDocument();
});
