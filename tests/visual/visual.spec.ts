import { expect, test, type Locator, type Page, type TestInfo } from '@playwright/test';
import { mkdir } from 'node:fs/promises';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { appViews } from '../../src/lib/appViews';
import visualManifest from './manifest.json' with { type: 'json' };

type Theme = 'light' | 'dark';
type ViewId = 'all' | 'codex' | 'claude' | 'instructions' | 'settings';

const FIXED_TIME = new Date('2026-07-29T15:30:00.000Z');
const visualStyles = readFileSync(new URL('./screenshot.css', import.meta.url), 'utf8');

interface VisitOptions {
  surface?: 'widget';
  scenario?: string;
  theme?: Theme;
  view?: ViewId;
}

interface ScreenshotOptions {
  fullPage?: boolean;
}

type VisualTestBody = (page: Page) => Promise<void>;

function visualUrl(scenario: string): string {
  return `/?visualScenario=${encodeURIComponent(scenario)}`;
}

function isAllowedConsoleError(page: Page, text: string): boolean {
  // Playwright's installed clock tries to run inside every frame. The export's
  // script-free opaque sandbox correctly rejects that injected harness script.
  if (text === "Blocked script execution in 'about:srcdoc' because the document's frame is sandboxed and the 'allow-scripts' permission is not set."
    && page.frames().some(frame => frame.url() === 'about:srcdoc')) return true;
  const scenario = new URL(page.url()).searchParams.get('visualScenario');
  return scenario === 'updater-error'
    && /^update install failed: Error: Fixture updater install failed\.(?:\n|$)/.test(text);
}

async function visit(page: Page, options: VisitOptions = {}): Promise<void> {
  const { scenario = 'default', theme = 'light', view = 'all' } = options;
  await page.addInitScript(({ selectedTheme, css }) => {
    // Only configure the application. Export previews deliberately have opaque origins.
    if (window !== window.top) return;
    localStorage.setItem('themePreference', selectedTheme);
    const applyVisualCss = () => {
      const style = document.createElement('style');
      style.dataset.visualTest = 'true';
      style.textContent = css;
      document.head.append(style);
    };
    if (document.head) applyVisualCss();
    else document.addEventListener('DOMContentLoaded', applyVisualCss, { once: true });
  }, { selectedTheme: theme, css: visualStyles });

  await page.goto(visualUrl(scenario) + (options.surface === 'widget' ? '&surface=widget' : ''), { waitUntil: 'domcontentloaded' });
  if (options.surface === 'widget') {
    await expect(page.getByRole('main', { name: 'Local quota and usage widget' })).toBeVisible();
    await expect(page.getByText('Snapshot computed:', { exact: false })).toBeVisible();
    await page.evaluate(async () => { await document.fonts.ready; });
    await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
    return;
  }
  await page.locator('nav[aria-label="Views"]').waitFor();
  await page.evaluate(async () => { await document.fonts.ready; });
  await expect(page.locator('nav[aria-label="Views"]')).toBeVisible();
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);

  if (view !== 'all') {
    await page.getByRole('button', { name: viewLabel(view), exact: true }).click();
  }
}

function viewLabel(view: ViewId): string {
  return {
    all: 'All',
    codex: 'Codex',
    claude: 'Claude Code',
    instructions: 'Instructions',
    settings: 'Settings',
  }[view];
}

async function openAnalytics(page: Page, group = 'Usage'): Promise<void> {
  await page.getByRole('button', { name: 'Analytics', exact: true }).filter({ visible: true }).click();
  await page.getByRole('button', { name: group, exact: true }).filter({ visible: true }).click();
}

async function openSettingsSection(page: Page, section: string): Promise<void> {
  const labels: Record<string, string> = { general: 'General & sources', projects: 'Projects & history', pricing: 'Pricing', integrations: 'Integrations', alerts: 'Alerts & widget', diagnostics: 'Diagnostics' };
  const selector = page.getByLabel('Settings section', { exact: true });
  await selector.or(page.getByRole('navigation', { name: 'Settings sections' })).filter({ visible: true }).first().waitFor();
  if (await selector.isVisible()) await selector.selectOption(section);
  else await page.getByRole('navigation', { name: 'Settings sections' }).getByRole('button', { name: labels[section], exact: true }).click();
}

async function expectVisualReady(page: Page): Promise<void> {
  await page.evaluate(async () => { await document.fonts.ready; });
  await expect(page.locator('body')).toBeVisible();
}

async function expectSessionRollup(page: Page, visible: number, total = visible): Promise<void> {
  const compact = page.getByTestId('compact-summary').filter({ visible: true });
  if (await compact.isVisible()) {
    await expect(compact).toContainText(`Included in usage summary: ${visible}`);
    await expect(compact).toContainText(`Available before filters: ${total}`);
    return;
  }
  const sessionKpi = page
    .getByText('Sessions · All time', { exact: true })
    .filter({ visible: true })
    .locator('..');
  await expect(sessionKpi).toContainText('Included in usage summary');
  await expect(sessionKpi).toContainText(new RegExp(`Included in usage summary\\s*${visible}(?:\\s|$)`));
  await expect(sessionKpi).toContainText(`Available before filters: ${total}`);
}

async function scrollHeadingToTop(page: Page, name: string): Promise<void> {
  const settingsSections: Record<string, string> = { 'Watched roots': 'general', 'Retention and recovery': 'projects', 'Instruction inventory': 'integrations', 'Integration Center': 'integrations', 'Review install for Codex': 'integrations', 'Rate card': 'pricing', 'Windows scan performance': 'diagnostics' };
  if (settingsSections[name]) await openSettingsSection(page, settingsSections[name]);
  const heading = page.getByRole('heading', { name, exact: true });
  await heading.evaluate((element) => element.scrollIntoView({ block: 'start' }));
  await expect(heading).toBeInViewport();
}

async function capture(
  page: Page,
  testInfo: TestInfo,
  id: string,
  options: ScreenshotOptions = {},
): Promise<void> {
  await expectVisualReady(page);
  const currentDir = join(process.cwd(), 'output', 'playwright', 'current');
  await mkdir(currentDir, { recursive: true });
  const currentPath = join(currentDir, `${id}.png`);
  await page.screenshot({ path: currentPath, fullPage: options.fullPage ?? false, animations: 'disabled', caret: 'hide' });
  await testInfo.attach(`current-${id}`, { path: currentPath, contentType: 'image/png' });
  await expect(page).toHaveScreenshot(`${id}.png`, {
    fullPage: options.fullPage ?? false,
    animations: 'disabled',
    caret: 'hide',
  });
}

const declaredSnapshotIds = new Set<string>(visualManifest.snapshots);
const registeredSnapshotIds = new Set<string>();
const duplicateManifestIds = visualManifest.snapshots.filter(
  (id, index, ids) => ids.indexOf(id) !== index,
);

if (duplicateManifestIds.length > 0) {
  throw new Error(`Duplicate visual manifest IDs: ${[...new Set(duplicateManifestIds)].join(', ')}`);
}

function visualTest(
  id: string,
  title: string,
  body: VisualTestBody,
  options: ScreenshotOptions = {},
): void {
  if (!declaredSnapshotIds.has(id)) {
    throw new Error(`Visual test "${title}" registered undeclared snapshot ID: ${id}`);
  }
  if (registeredSnapshotIds.has(id)) {
    throw new Error(`Visual snapshot ID registered more than once: ${id}`);
  }
  registeredSnapshotIds.add(id);

  test(title, async ({ page }, testInfo) => {
    await body(page);
    await capture(page, testInfo, id, options);
  });
}

function visualPanelTest(id: string, title: string, body: (page: Page) => Promise<Locator>): void {
  if (!declaredSnapshotIds.has(id) || registeredSnapshotIds.has(id)) {
    throw new Error(`Visual panel snapshot ID missing or duplicate: ${id}`);
  }
  registeredSnapshotIds.add(id);
  test(title, async ({ page }, testInfo) => {
    const sourcePanel = await body(page);
    await expectVisualReady(page);
    await sourcePanel.evaluate((element, snapshotId) => {
      const clone = element.cloneNode(true) as HTMLElement;
      clone.dataset.visualPanelCapture = snapshotId;
      clone.style.position = 'absolute';
      clone.style.top = '0';
      clone.style.left = '0';
      clone.style.width = `${element.getBoundingClientRect().width}px`;
      clone.style.zIndex = '2147483647';
      document.body.appendChild(clone);
    }, id);
    const panel = page.locator(`[data-visual-panel-capture="${id}"]`);
    const currentDir = join(process.cwd(), 'output', 'playwright', 'current');
    await mkdir(currentDir, { recursive: true });
    const currentPath = join(currentDir, `${id}.png`);
    await panel.screenshot({ path: currentPath, animations: 'disabled', caret: 'hide' });
    await testInfo.attach(`current-${id}`, { path: currentPath, contentType: 'image/png' });
    await expect(panel).toHaveScreenshot(`${id}.png`, { animations: 'disabled', caret: 'hide' });
  });
}

function assertManifestCasesAreRegistered(): void {
  const unregistered = visualManifest.snapshots.filter((id) => !registeredSnapshotIds.has(id));
  if (unregistered.length > 0) {
    throw new Error(`Manifest snapshots without a visual test: ${unregistered.join(', ')}`);
  }
}

visualTest('widget-stale-quota', 'local widget stale quota at compact width', async (page) => {
  await page.setViewportSize({ width: 360, height: 440 });
  await visit(page, { surface: 'widget', scenario: 'widget-stale' });
  await expect(page.getByText('Recorded 37% remaining')).toBeVisible();
});
visualTest('widget-partial-usage', 'local widget partial usage in dark theme', async (page) => {
  await page.setViewportSize({ width: 480, height: 640 });
  await visit(page, { surface: 'widget', scenario: 'widget-usage', theme: 'dark' });
  await expect(page.getByText(/Partial snapshot/)).toBeVisible();
});
visualTest('widget-empty-minimum', 'local widget empty usage at minimum size', async (page) => {
  await page.setViewportSize({ width: 300, height: 220 });
  await visit(page, { surface: 'widget', scenario: 'widget-empty' });
  await expect(page.getByText('0 tokens')).toBeVisible();
});
visualTest('widget-settings-opt-in', 'local widget visibility settings remain opt-in', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'alerts');
  await page.getByRole('heading', { name: 'Compact local widget', exact: true }).scrollIntoViewIfNeeded();
  await expect(page.getByRole('checkbox', { name: /Show widget now/ })).not.toBeChecked();
});

visualTest('calendar-activity', 'calendar heatmap and daily trend', async (page) => {
  await visit(page, { view: 'codex' });
  await openAnalytics(page);
  const calendar = page.getByTestId('calendar-activity').filter({ visible: true });
  await expect(calendar.getByTestId('calendar-total')).toBeVisible();
  await calendar.scrollIntoViewIfNeeded();
});

visualTest('calendar-partial-narrow', 'partial recorded history calendar at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { scenario: 'history-partial', view: 'codex' });
  await openAnalytics(page);
  const calendar = page.getByTestId('calendar-activity').filter({ visible: true });
  await expect(calendar.getByTestId('calendar-total')).toContainText('partial history');
  await calendar.scrollIntoViewIfNeeded();
});

visualTest('activity-summary-preview', 'local activity SVG and Markdown preview', async (page) => {
  await visit(page, { view: 'codex' });
  await page.clock.setFixedTime(FIXED_TIME);
  await openAnalytics(page);
  const calendar = page.getByTestId('calendar-activity').filter({ visible: true });
  await expect(calendar.getByTestId('calendar-total')).toBeVisible();
  await calendar.getByRole('button', { name: 'Preview summary card' }).click();
  await expect(page.getByRole('dialog')).toBeVisible();
  await expect(page.getByAltText('Exact local SVG activity summary preview')).toBeVisible();
});

visualTest('activity-summary-partial-narrow', 'partial activity summary keeps coverage at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { scenario: 'history-partial', view: 'codex' });
  await page.clock.setFixedTime(FIXED_TIME);
  await openAnalytics(page);
  const calendar = page.getByTestId('calendar-activity').filter({ visible: true });
  await expect(calendar.getByTestId('calendar-total')).toContainText('partial history');
  await calendar.getByLabel('Activity metric').selectOption('tool_calls');
  await calendar.getByRole('button', { name: 'Preview summary card' }).click();
  await expect(page.getByRole('dialog')).toBeVisible();
  await expect(page.getByLabel('Companion Markdown')).toHaveValue(/Partial recorded history/);
});

test.beforeEach(async ({ page }) => {
  await page.clock.install({ time: FIXED_TIME });
  page.on('pageerror', (error) => {
    throw new Error(`Unexpected page error: ${error.message}`);
  });
  page.on('console', (message) => {
    if (message.type() === 'error' && !isAllowedConsoleError(page, message.text())) {
      throw new Error(`Unexpected browser console error: ${message.text()}`);
    }
  });
});

const primaryViews: ReadonlyArray<{ id: ViewId; label: string }> = [
  { id: 'all', label: 'All' },
  { id: 'codex', label: 'Codex' },
  { id: 'claude', label: 'Claude Code' },
  { id: 'instructions', label: 'Instructions' },
  { id: 'settings', label: 'Settings' },
];

for (const { id: view, label } of primaryViews) {
  for (const theme of ['light', 'dark'] as const) {
    visualTest(`primary-${view}-${theme}-desktop`, `primary ${label} ${theme} desktop`, async (page) => {
      await visit(page, { theme, view });
      if (view === 'instructions') {
        await expect(page.getByRole('heading', { name: 'Instructions', exact: true })).toBeVisible();
        await expect(page.getByText('Project instructions')).toBeVisible();
      } else if (view === 'settings') {
        await expect(page.getByRole('heading', { name: 'About & updates', exact: true })).toBeVisible();
      } else {
        const grid = page.locator('[data-testid="session-grid-region"]:visible');
        await expect(grid).toBeVisible();
        await expect(grid.getByRole('columnheader', { name: /^(Est\.|Cost)/i })).toBeInViewport({ ratio: 1 });
        await expect(grid).toContainText(view === 'claude' ? 'Dark mode palette sweep' : 'Add dark mode toggle');
        await expectSessionRollup(page, view === 'all' ? 15 : view === 'codex' ? 8 : 7);
      }
    });
  }
}

visualTest('session-selected-detail', 'session selected detail', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.clock.runFor(500);
  await expect(page.locator('[aria-label="Session details"]:visible')).toContainText('Add dark mode toggle');
  await expectSessionRollup(page, 8);
});

test('session columns stay aligned while scrolling a large history beside details', async ({ page }) => {
  await page.setViewportSize({ width: 1236, height: 852 });
  await visit(page);
  await page.goto('/?visualScenario=default&stress=550');
  const grid = page.getByTestId('session-grid-region').filter({ visible: true });
  const rows = grid.getByRole('button', { name: /^Select session / });
  await expect(rows.first()).toBeVisible();
  await rows.first().click();
  await expect(page.locator('[aria-label="Session details"]:visible')).toBeVisible();
  await page.clock.runFor(500);
  const viewport = grid.getByRole('columnheader').first().locator('../..');
  const geometry = () => viewport.evaluate(element => {
    const header = element.querySelector('[role="row"]')!;
    const row = element.querySelector('[aria-label^="Select session "]')!;
    const cells = [...row.children].map(cell => cell.getBoundingClientRect());
    const headings = [...header.children].map(cell => cell.getBoundingClientRect());
    const totals = [...element.lastElementChild!.children].map(cell => cell.getBoundingClientRect());
    return {
      aligned: cells.every((cell, index) => Math.abs(cell.x - headings[index].x) < 1 && Math.abs(cell.x - totals[index].x) < 1),
      separated: cells.every((cell, index) => index === 0 || cell.left >= cells[index - 1].right + 8),
      sticky: Math.abs(header.getBoundingClientRect().top - element.getBoundingClientRect().top) < 1,
      overflow: element.scrollWidth > element.clientWidth,
      renderedRows: element.querySelectorAll('[aria-label^="Select session "]').length,
    };
  });
  expect(await geometry()).toMatchObject({ aligned: true, separated: true, sticky: true, overflow: true });
  expect((await geometry()).renderedRows).toBeLessThan(100);
  const firstName = await rows.first().getAttribute('aria-label');
  await viewport.evaluate(element => { element.scrollTop = 1500; element.scrollLeft = 320; });
  await page.clock.runFor(100);
  await expect(rows.first()).not.toHaveAttribute('aria-label', firstName!);
  expect(await geometry()).toMatchObject({ aligned: true, separated: true, sticky: true, overflow: true });
});

visualTest('session-context-menu', 'session context menu', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click({ button: 'right' });
  await expect(page.getByRole('menu', { name: /Export Add dark mode toggle/ })).toBeVisible();
  await expectSessionRollup(page, 8);
});

async function openExecutionBoard(page: Page) {
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click({ button: 'right' });
  await page.getByRole('menuitem', { name: 'Compare execution' }).click();
  const board = page.getByRole('dialog', { name: 'Execution board' });
  await expect(board.getByText(/2 visited records/)).toBeVisible();
  return board;
}

visualTest('execution-board-overlap', 'execution board shows bounded overlapping parent and child activity', async (page) => {
  await visit(page, { view: 'codex' });
  const board = await openExecutionBoard(page);
  await board.getByText('Select sessions (1/8)').click();
  await board.getByRole('checkbox', { name: /Search cookbook/ }).check();
  await expect(board.getByText(/Recorded parent: Add dark mode toggle/)).toBeVisible();
  await board.getByText('Select sessions (2/8)').click();
  const parent = board.getByRole('region', { name: 'Execution of Add dark mode toggle' });
  await parent.getByRole('button', { name: 'Load next bounded page' }).click();
  await expect(parent.getByText(/4 visited records/)).toBeVisible();
  await expect(board.getByText(/partial coverage; unvisited records/)).toBeVisible();
  await expect(board.getByRole('group', { name: 'Transcript inspector' })).toHaveCount(0);
});

visualTest('execution-board-comparison', 'execution board lazily compares two exact bounded source panes', async (page) => {
  await visit(page, { view: 'codex' });
  const board = await openExecutionBoard(page);
  await board.getByText('Select sessions (1/8)').click();
  await board.getByRole('checkbox', { name: /Search cookbook/ }).check();
  await board.getByText('Select sessions (2/8)').click();
  await board.getByRole('region', { name: 'Execution of Add dark mode toggle' }).getByRole('button', { name: 'Inspect / compare' }).click();
  await board.getByRole('region', { name: /Execution of Search cookbook/ }).getByRole('button', { name: 'Inspect / compare' }).click();
  await expect(board.getByRole('group', { name: 'Transcript inspector' })).toHaveCount(2);
  await expect(board.getByRole('button', { name: 'Collapse user' })).toHaveCount(2);
  await expect(board.getByRole('button', { name: 'Bookmark record', exact: true })).toHaveCount(0);
  await board.getByRole('heading', { name: 'Source comparison' }).scrollIntoViewIfNeeded();
});

visualTest('execution-board-narrow-coverage', 'execution board has honest partial and empty selection states at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 900 });
  await visit(page, { view: 'codex', theme: 'dark' });
  const board = await openExecutionBoard(page);
  await expect(board.getByText(/partial coverage; unvisited records/)).toBeVisible();
  await board.getByText('Select sessions (1/8)').click();
  await board.getByRole('button', { name: 'Clear selection' }).click();
  await expect(board.getByText(/Select sessions to compare/)).toBeVisible();
  await board.getByRole('checkbox', { name: /Search cookbook/ }).check();
  await expect(board.getByText('Parent relationship unresolved in selection')).toBeVisible();
  await board.getByText('Select sessions (1/8)').click();
  const bounds = await board.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('sessions-filtered-empty', 'session filtered empty', async (page) => {
  await visit(page, { view: 'all' });
  await page.getByRole('searchbox', { name: 'Search sessions' }).fill('no matching visual fixture');
  await expect(page.getByText('No sessions match the current filters.')).toBeVisible();
});

visualTest('sessions-true-empty', 'session true empty', async (page) => {
  await visit(page, { scenario: 'sessions-empty', view: 'all' });
  await expect(page.getByText('No sessions found').filter({ visible: true })).toBeVisible();
});

visualTest('sessions-scanning', 'session scanning', async (page) => {
  await visit(page, { scenario: 'sessions-scanning', view: 'all' });
  await expect(page.getByText(/Scanning your sessions|Scanning sessions/).first()).toBeVisible();
});

test('accounting refresh status does not move dashboard or session grid', async ({ page }) => {
  for (const width of [1200, 760]) {
    await page.setViewportSize({ width, height: 900 });
    await visit(page);
    const grid = page.getByTestId('session-grid-region').filter({ visible: true });
    await expect(grid.getByRole('button', { name: /^Select session / }).first()).toBeVisible();
    await expect(page.getByTestId('accounting-table-status')).toHaveCount(0);
    const overview = page.getByText('Overview · All time', { exact: true }).filter({ visible: true });
    const overviewPanel = page.locator('details.session-overview').filter({ visible: true });
    const overviewToggle = overviewPanel.locator(':scope > summary');
    if (width < 800) {
      if (!(await overviewPanel.evaluate((element: HTMLDetailsElement) => element.open))) await overviewToggle.click();
      await expect(overviewPanel).toHaveAttribute('open', '');
    }

    const geometry = async () => {
      const spendCard = page.getByText('Combined API estimate · All time', { exact: true }).filter({ visible: true }).locator('../../..');
      const sessionsCard = page.getByText('Sessions · All time', { exact: true }).filter({ visible: true }).locator('../..');
      const header = grid.getByRole('columnheader').first().locator('..');
      const footer = grid.getByText('Totals · in view', { exact: true }).locator('..');
      return Promise.all([spendCard, sessionsCard, header, footer].map(async locator => {
        const box = await locator.boundingBox();
        expect(box).not.toBeNull();
        return { x: box!.x, y: box!.y, width: box!.width, height: box!.height };
      }));
    };
    const before = await geometry();

    await page.evaluate(() => {
      const internals = (window as any).__TAURI_INTERNALS__;
      const invoke = internals.invoke.bind(internals);
      let release!: () => void;
      const gate = new Promise<void>(resolve => { release = resolve; });
      internals.invoke = (cmd: string, args: unknown, options: unknown) =>
        cmd === 'sessions_in_ranges' ? gate.then(() => invoke(cmd, args, options)) : invoke(cmd, args, options);
      (window as any).__releaseAccountingRefresh = release;
    });

    const summary = await page.evaluate(() => (window as any).__TAURI_INTERNALS__.invoke('list_sessions').then((rows: any[]) => rows[0]));
    for (let update = 1; update <= 2; update++) {
      await page.evaluate(async ({ session, update }) => {
        await (window as any).__TAURI_INTERNALS__.invoke('plugin:event|emit', {
          event: 'session-updated',
          payload: { ...session, total_turns: session.total_turns + update },
        });
      }, { session: summary, update });
      await expect(page.getByTestId('accounting-table-status')).toContainText(/Previous verified usage.*refreshing/);
      expect(await geometry()).toEqual(before);
    }

    const status = page.getByTestId('accounting-table-status');
    const statusBox = await status.boundingBox();
    const spendBox = await page.getByText('Combined API estimate · All time', { exact: true }).filter({ visible: true }).locator('../../..').boundingBox();
    expect(statusBox).not.toBeNull();
    expect(spendBox).not.toBeNull();
    expect(statusBox!.y + statusBox!.height).toBeLessThanOrEqual(spendBox!.y + 0.5);

    if (width < 800) {
      if (await overviewPanel.evaluate((element: HTMLDetailsElement) => element.open)) await overviewToggle.click();
      await expect(overviewPanel).not.toHaveAttribute('open', '');
      await openAnalytics(page);
      await expect(page.getByTestId('analytics-panel').filter({ visible: true })).toBeVisible();
      await expect(grid).toBeHidden();
      await page.getByRole('button', { name: 'Sessions', exact: true }).filter({ visible: true }).click();
      await expect(status).toContainText(/Previous verified usage.*refreshing/);
      await expect(grid.getByRole('columnheader').first()).toBeVisible();
      if (!(await overviewPanel.evaluate((element: HTMLDetailsElement) => element.open))) await overviewToggle.click();
      await expect(overviewPanel).toHaveAttribute('open', '');
      await expect(status).toBeVisible();
      expect(await geometry()).toEqual(before);
    }

    await page.evaluate(() => (window as any).__releaseAccountingRefresh());
    await expect(status).toHaveCount(0);
    expect(await geometry()).toEqual(before);
  }
});

visualTest('sessions-subagents-collapsed', 'session subagents collapsed', async (page) => {
  await visit(page, { view: 'codex' });
  const collapse = page.getByRole('button', { name: /Collapse subagent rows for Add dark mode toggle/ });
  await expect(collapse).toBeVisible();
  await collapse.click();
  await expect(page.getByRole('button', { name: /Expand subagent rows for Add dark mode toggle/ })).toBeVisible();
  await expectSessionRollup(page, 8);
});

visualTest('sessions-subagent-drilldown', 'session subagent drill-down with per-run detail', async (page) => {
  await visit(page, { view: 'codex' });
  // The subagent-count chip scopes the grid to one parent and its runs, which
  // also flattens the ordering so a column sort ranks the runs against
  // each other rather than nesting them under the parent.
  await page.getByRole('button', { name: /Show only .* and its \d+ subagent runs?/ }).first().click();
  await expect(page.getByRole('button', { name: 'Show all sessions' })).toBeVisible();
  await expect(page.getByText('and its subagent runs')).toBeVisible();
});

visualTest('sessions-availability-fallback', 'session availability, fallback, and unpriced indicators', async (page) => {
  await visit(page, { scenario: 'sessions-availability-fallback', view: 'codex' });
  await expect(page.getByText(/^estimate · 1 unpriced model excluded$/i).filter({ visible: true })).toBeVisible();
  await expect(page.getByText(/^1 unpriced model excluded · 1 fallback rate used$/i).filter({ visible: true })).toBeVisible();
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.clock.runFor(500);
  await expect(page.locator('[aria-label="Session details"]:visible')).toContainText('source missing');
  await expect(page.locator('[title^="Fallback rate used"]:visible').first()).toBeVisible();
  await expectSessionRollup(page, 8);
});

visualTest('tool-dimensions', 'issue #44 tool, MCP, shell, and context attribution', async (page) => {
  // Issue #44's aggregate panel (ToolImpact.svelte) had zero visual coverage
  // before this test — the fixtures never rendered it. The 'tool-dimensions'
  // scenario adds a genuine Gemini CLI session (dev-mock.ts) rather than
  // overriding any provider's capability flags — Gemini CLI truly lacks
  // mcp_dimension/shell_dimension in provider.rs, so viewing only its tab
  // makes the panel render a real "Unavailable" for those two dimensions
  // while still showing real language and context-source data (both
  // provider-agnostic signals it does support) — the exact
  // unavailable-vs-zero distinction this issue exists to capture, with no
  // fixture-only fiction involved.
  await visit(page, { scenario: 'tool-dimensions' });
  await page.getByRole('button', { name: 'Gemini CLI', exact: true }).click();
  await openAnalytics(page, 'Tools & context');
  const dimensionSummary = page
    .getByText('Tool, MCP, shell & context attribution', { exact: false })
    .filter({ visible: true });
  await expect(dimensionSummary).toBeVisible();
  await dimensionSummary.click();
  await expect(page.getByText('Context source', { exact: true }).filter({ visible: true })).toBeVisible();
  await expect(page.getByText(/Unavailable — no provider/).filter({ visible: true }).first()).toBeVisible();
  await expect(page.getByText('python', { exact: true }).filter({ visible: true })).toBeVisible();
  const conversationCacheRow = page.getByText('Conversation / cache reuse').filter({ visible: true });
  await expect(conversationCacheRow).toBeVisible();
  // Scroll so the screenshot itself shows both the "Unavailable" rendering
  // and the real language/context-source data in one frame, not just DOM
  // presence.
  await conversationCacheRow.evaluate((element) => element.scrollIntoView({ block: 'end' }));
});

test.describe('narrow session drawer', () => {
  test.use({ viewport: { width: 800, height: 600 } });

  for (const view of ['all', 'codex', 'claude'] as const) {
    visualTest(`primary-${view}-narrow`, `primary ${view} narrow`, async (page) => {
      await visit(page, { view });
      await expect(page.locator('[data-testid="session-grid-region"]:visible')).toBeVisible();
      const overview = page.getByText('Overview · All time', { exact: true }).filter({ visible: true });
      await overview.click();
      await expectSessionRollup(page, view === 'all' ? 15 : view === 'codex' ? 8 : 7);
      await overview.click();
    });
  }

  visualTest('session-narrow-detail-overlay', 'selected session is rendered in an overlay', async (page) => {
    await visit(page, { view: 'codex' });
    const overview = page.getByText('Overview · All time', { exact: true }).filter({ visible: true });
    await overview.click();
    await expectSessionRollup(page, 8);
    await overview.click();
    await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
    await page.clock.runFor(500);
    await expect(page.getByRole('dialog', { name: 'Session details' })).toBeVisible();
  });

  for (const theme of ['light', 'dark'] as const) {
    test(`session comparison and analytics stay usable in a short ${theme} window`, async ({ page }) => {
      await visit(page, { theme });
      const grid = page.locator('[data-testid="session-grid-region"]:visible');
      for (const name of [/^Name/i, /^Est\. USD/i, /^Total tok/i]) {
        await expect(grid.getByRole('columnheader', { name })).toBeInViewport({ ratio: 1 });
      }
      const contrast = await grid.getByRole('columnheader', { name: /^Name/i }).evaluate((element) => {
        const foreground = getComputedStyle(element).color;
        let surface: Element | null = element;
        while (surface && getComputedStyle(surface).backgroundColor === 'rgba(0, 0, 0, 0)') surface = surface.parentElement;
        const background = getComputedStyle(surface!).backgroundColor;
        const luminance = (color: string) => {
          const [r, g, b] = color.match(/[\d.]+/g)!.slice(0, 3).map(Number).map(channel => {
            const value = channel / 255;
            return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
          });
          return 0.2126 * r + 0.7152 * g + 0.0722 * b;
        };
        const values = [luminance(foreground), luminance(background)].sort((a, b) => b - a);
        return (values[0] + 0.05) / (values[1] + 0.05);
      });
      expect(contrast).toBeGreaterThanOrEqual(4.5);

      const toggle = page.getByRole('button', { name: 'Analytics', exact: true }).filter({ visible: true });
      await toggle.press('Enter');
      const analytics = page.locator('[data-testid="analytics-panel"]:visible');
      await expect(analytics).toBeVisible();
      expect((await analytics.boundingBox())!.height).toBeGreaterThanOrEqual(200);
      await expect(grid).toBeHidden();
      await expect(toggle).toBeInViewport({ ratio: 1 });
      await analytics.evaluate(element => { element.scrollTop = element.scrollHeight; });
      await expect(toggle).toBeInViewport({ ratio: 1 });
      await page.getByRole('button', { name: 'Sessions', exact: true }).filter({ visible: true }).press('Enter');
      await expect(analytics).toBeHidden();
      await expect(grid.getByRole('columnheader', { name: /^Est\. USD/i })).toBeInViewport({ ratio: 1 });
    });
  }
});

visualTest('instructions-preview', 'instructions preview', async (page) => {
  await visit(page, { view: 'instructions' });
  await expect(page.getByText('Project instructions')).toBeVisible();
});

visualTest('instructions-raw', 'instructions raw content', async (page) => {
  await visit(page, { view: 'instructions' });
  await page.getByRole('button', { name: 'Raw', exact: true }).click();
  await expect(page.locator('pre')).toContainText('Project instructions');
});

visualTest('instructions-empty', 'instructions empty inventory', async (page) => {
  await visit(page, { scenario: 'instructions-empty', view: 'instructions' });
  await expect(page.getByText(/No matching instruction files/)).toBeVisible();
});

visualTest('instructions-loading', 'instructions loading inventory', async (page) => {
  await visit(page, { scenario: 'instructions-loading', view: 'instructions' });
  await expect(page.getByRole('button', { name: /Cancel|Cancelling/ })).toBeVisible();
});

visualTest('instructions-inventory-error', 'instructions inventory error', async (page) => {
  await visit(page, { scenario: 'instructions-error', view: 'instructions' });
  await expect(page.getByRole('alert')).toBeVisible();
});

visualTest('instructions-content-error', 'instructions content error', async (page) => {
  await visit(page, { scenario: 'instructions-content-error', view: 'instructions' });
  await expect(page.getByText(/could not|failed|error/i).last()).toBeVisible();
});

visualTest('history-purge-review', 'history purge review requires confirmation', async (page) => {
  await visit(page, { scenario: 'history-purge', view: 'settings' });
  await openSettingsSection(page, 'projects');
  await page.getByRole('button', { name: 'Review eligible history…' }).click();
  await expect(page.getByLabel('Purge confirmation')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Purge reviewed history' })).toBeDisabled();
  await scrollHeadingToTop(page, 'Retention and recovery');
});

visualTest('history-recovery-review', 'history recovery review stays usable at narrow width', async (page) => {
  await page.setViewportSize({ width: 640, height: 900 });
  await visit(page, { scenario: 'history-recovery', view: 'settings' });
  await openSettingsSection(page, 'projects');
  await page.getByRole('button', { name: 'Preserve and rebuild readable history…' }).click();
  await expect(page.getByLabel('Recovery confirmation')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Preserve and rebuild', exact: true })).toBeDisabled();
  await scrollHeadingToTop(page, 'Retention and recovery');
});

visualTest('settings-roots', 'settings roots', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'general');
  await scrollHeadingToTop(page, 'Watched roots');
});

visualTest('settings-instructions', 'settings instruction inventory', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'integrations');
  await scrollHeadingToTop(page, 'Instruction inventory');
});

visualTest('integration-dark', 'integration evidence states in dark theme', async (page) => {
  await visit(page, { view: 'settings', theme: 'dark' });
  await openSettingsSection(page, 'integrations');
  await expect(page.getByRole('article', { name: 'Codex integration' })).toContainText('Not configured');
  await scrollHeadingToTop(page, 'Integration Center');
});

visualTest('integration-narrow-preview', 'integration review remains usable in a narrow window', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'integrations');
  const card = page.getByRole('article', { name: 'Codex integration' });
  await card.getByRole('button', { name: 'Preview setup', exact: true }).click();
  await scrollHeadingToTop(page, 'Review install for Codex');
  // Existing top-level navigation is wider than this viewport; keep the
  // component evidence at the left edge instead of inheriting scrollIntoView's
  // horizontal navigation adjustment.
  await page.evaluate(() => { document.querySelectorAll('*').forEach((element) => { element.scrollLeft = 0; }); });
  await expect(page.getByRole('button', { name: 'Apply reviewed change' })).toBeVisible();
  const integration = page.locator('section[aria-labelledby="integration-heading"]');
  expect(await integration.evaluate((element) => element.scrollWidth)).toBeLessThanOrEqual(500);
  expect((await integration.boundingBox())!.x + (await integration.boundingBox())!.width).toBeLessThanOrEqual(500);
  expect((await integration.boundingBox())!.x).toBeGreaterThanOrEqual(0);
});

visualTest('settings-rates', 'settings rates frame', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'pricing');
  await page.getByRole('heading', { name: 'Rate card', exact: true }).scrollIntoViewIfNeeded();
});

test('offline FX draft survives keyboard input and saves backend delivery evidence', async ({ page }, testInfo) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'pricing');
  await page.getByLabel('Use a user-supplied FX rate').check();
  await page.getByLabel('Original money currency').selectOption('USD');
  await page.getByLabel('Display currency').selectOption('EUR');
  const rate = page.getByLabel('Display units per original unit');
  await rate.fill('');
  await rate.pressSequentially('0.');
  await expect(rate).toHaveValue('0.');
  await rate.pressSequentially('9');
  const timestamp = page.getByLabel('Rate timestamp (UTC)');
  await timestamp.pressSequentially('2026-10-');
  await expect(timestamp).toHaveValue('2026-10-');
  await timestamp.pressSequentially('01T12:30:00');
  await page.getByLabel('User-supplied source').pressSequentially('Synthetic offline quote');
  const section = page.getByRole('heading', { name: 'Rate card', exact: true }).locator('..');
  await section.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(section.getByText(/Loaded source: saved override/)).toBeVisible();
  await expect(rate).toHaveValue('0.9');
  await expect(timestamp).toHaveValue('2026-10-01T12:30:00');
  await timestamp.scrollIntoViewIfNeeded();
  await testInfo.attach('offline-fx-editor', { body: await page.screenshot(), contentType: 'image/png' });
});

visualTest('settings-rate-validation-error', 'settings rate validation error', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'pricing');
  await page.getByRole('heading', { name: 'Rate card', exact: true }).scrollIntoViewIfNeeded();
  const fallback = page.locator('#fallback-model');
  await fallback.selectOption('');
  await page.getByRole('button', { name: 'Save', exact: true }).last().click();
  await expect(page.getByText(/fallback model/i).last()).toBeVisible();
});

visualTest('settings-save-error', 'settings save error', async (page) => {
  await visit(page, { scenario: 'settings-save-error', view: 'settings' });
  await openSettingsSection(page, 'general');
  await page.getByRole('heading', { name: 'Watched roots', exact: true }).scrollIntoViewIfNeeded();
  await page.getByPlaceholder('/absolute/path/to/sessions').fill('/visual/failing-root');
  await page.getByRole('button', { name: 'Add', exact: true }).first().click();
  await page.getByRole('button', { name: 'Save changes', exact: true }).click();
  await expect(page.getByText(/could not|failed|error/i).last()).toBeVisible();
});

visualTest('defender-slow-banner', 'defender slow scan banner', async (page) => {
  await visit(page, { scenario: 'defender-slow', view: 'all' });
  await expect(page.getByText(/Windows Defender/)).toBeVisible();
  await expectSessionRollup(page, 15);
});

visualTest('defender-error', 'defender error', async (page) => {
  await visit(page, { scenario: 'defender-error', view: 'all' });
  await page.getByRole('button', { name: 'Add exclusions…', exact: true }).click();
  await expect(page.getByText(/could not|failed|error/i).first()).toBeVisible();
  await expectSessionRollup(page, 15);
});

test('Defender verification survives Settings remount and suppresses the slow-scan prompt', async ({ page }) => {
  await visit(page, { scenario: 'defender-slow', view: 'settings' });
  await openSettingsSection(page, 'diagnostics');
  await page.getByRole('heading', { name: 'Windows scan performance', exact: true }).scrollIntoViewIfNeeded();
  await page.getByRole('button', { name: 'Exclude session folders from Defender…', exact: true }).click();
  const verifiedStatus = page.getByRole('status').filter({ hasText: 'Last verified' });
  await expect(verifiedStatus).toContainText('for 3 session folders.');

  await page.getByRole('button', { name: 'All', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Add exclusions…', exact: true })).toHaveCount(0);

  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await openSettingsSection(page, 'diagnostics');
  await page.getByRole('heading', { name: 'Windows scan performance', exact: true }).scrollIntoViewIfNeeded();
  await expect(page.getByRole('status').filter({ hasText: 'Last verified' })).toContainText('for 3 session folders.');
});

visualTest('updater-available', 'updater available banner', async (page) => {
  await visit(page, { scenario: 'updater-available', view: 'all' });
  await expect(page.getByText('Version 9.9.9 is available.')).toBeVisible();
  await expectSessionRollup(page, 15);
});

visualTest('updater-installing', 'updater installing banner', async (page) => {
  await visit(page, { scenario: 'updater-installing', view: 'all' });
  await page.getByRole('button', { name: 'Update & restart', exact: true }).click();
  await expect(page.getByText('Downloading v9.9.9… 40%')).toBeVisible();
  await expectSessionRollup(page, 15);
});

visualTest('updater-error', 'updater installation error', async (page) => {
  await visit(page, { scenario: 'updater-error', view: 'all' });
  await page.getByRole('button', { name: 'Update & restart', exact: true }).click();
  await expect(page.getByText('Install failed — see console; you can retry.')).toBeVisible();
  await expectSessionRollup(page, 15);
});

test('project reassignment and restore stay usable in the narrow detail drawer', async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 600 });
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: 'Select session Add dark mode toggle', exact: true }).click();
  const editor = page.getByRole('region', { name: 'Session project', exact: true });
  await editor.getByRole('button', { name: 'Change project' }).click();
  await editor.getByRole('button', { name: 'Make standalone project' }).click();
  await expect(editor).toContainText('Standalone project');
  await editor.getByRole('button', { name: 'Change project' }).click();
  const destination = editor.getByLabel('Destination project');
  await destination.focus();
  await expect(destination).toBeFocused();
  await destination.selectOption({ label: 'demo' });
  await editor.getByRole('button', { name: 'Move session' }).click();
  await expect(editor).not.toContainText('Standalone project');
  await editor.getByRole('button', { name: 'Change project' }).click();
  await editor.getByRole('button', { name: 'Restore detected project' }).click();
  await editor.getByRole('button', { name: 'Change project' }).click();
  await expect(editor.getByRole('button', { name: 'Restore detected project' })).toHaveCount(0);
  await editor.getByRole('button', { name: 'Cancel', exact: true }).click();
});

async function openQuotaPanel(page: Page, id: string): Promise<ReturnType<Page['locator']>> {
  await openAnalytics(page);
  const analytics = page.locator('[data-testid="analytics-panel"]:visible');
  const panel = analytics.getByTestId(id);
  await panel.locator(':scope > summary').click();
  await panel.scrollIntoViewIfNeeded();
  return panel;
}

visualTest('quota-budget-editor-narrow', 'quota project USD editor at narrow width', async (page) => {
  await page.setViewportSize({ width: 800, height: 800 });
  await visit(page, { view: 'codex' });
  const budgets = await openQuotaPanel(page, 'quota-budgets-panel');
  await budgets.getByRole('button', { name: 'Add budget' }).click();
  await budgets.getByLabel('Budget type').selectOption('usd');
  await budgets.getByLabel('Project scope').selectOption({ label: 'demo' });
  await budgets.getByLabel('Threshold (USD)').fill('10');
  await expect(budgets.getByRole('button', { name: 'Save budget' })).toBeEnabled();
  await budgets.getByRole('button', { name: 'Save budget' }).focus();
  await expect(budgets.getByRole('button', { name: 'Save budget' })).toBeFocused();
  await budgets.scrollIntoViewIfNeeded();
  // Scrolling can place the save button under the earlier Add budget pointer.
  // Keep the keyboard focus assertion while capturing a stable non-hover state.
  await page.mouse.move(0, 0);
});

visualTest('quota-live-off-and-lookup-error', 'quota lookup failure keeps live polling off', async (page) => {
  await visit(page, { view: 'codex', theme: 'dark' });
  const live = await openQuotaPanel(page, 'live-quota-accounts');
  await expect(live).toContainText('No accounts approved. Live polling is off.');
  await live.getByRole('button', { name: 'Allow one account lookup' }).click();
  await expect(live.getByRole('alert')).toBeVisible();
  await expect(live).toContainText('No accounts approved. Live polling is off.');
  await expect(live.getByRole('button', { name: 'Enable polling for this account' })).toHaveCount(0);
  await live.scrollIntoViewIfNeeded();
});

visualTest('transcript-recorded-edit', 'inspector shows recorded tool result and edit in source order', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Inspect transcript', exact: true }).click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await expect(inspector).toBeVisible();
  await inspector.getByRole('button', { name: 'Next page' }).click();
  await inspector.getByRole('button', { name: 'Expand tool', exact: true }).click();
  await inspector.getByRole('button', { name: 'Expand assistant', exact: true }).click();
  await expect(inspector.getByText('Recorded replacement · demo.ts')).toBeVisible();
  await expect(inspector.getByRole('button', { name: 'Find tool call', exact: true })).toBeVisible();
});

visualTest('transcript-narrow-anchor', 'inspector supports narrow anchor navigation and escape', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { view: 'codex', theme: 'dark' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Inspect transcript', exact: true }).click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await inspector.getByLabel('Record anchor').fill('synthetic:2');
  await inspector.getByRole('button', { name: 'Jump to record', exact: true }).click();
  await expect(inspector.getByRole('button', { name: 'Collapse tool', exact: true })).toBeVisible();
  await expect(inspector.getByText(/earlier records not inspected/)).toBeVisible();
  const bounds = await inspector.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
  await page.keyboard.press('Escape');
  await expect(inspector).toHaveCount(0);
  await page.getByRole('button', { name: 'Inspect transcript', exact: true }).click();
  await inspector.getByRole('button', { name: 'Expand user', exact: true }).click();
});

visualTest('transcript-bookmarks-narrow', 'private record bookmarks preserve exact keyboard navigation at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Inspect transcript', exact: true }).click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await inspector.getByRole('button', { name: 'Bookmark record', exact: true }).first().click();
  await expect(inspector.getByText('Record bookmarks (1)', { exact: true })).toBeVisible();
  await inspector.getByText('Record bookmarks (1)', { exact: true }).click();
  await inspector.getByRole('button', { name: 'Next page', exact: true }).click();
  const bookmark = inspector.getByRole('button', { name: 'Open bookmarked record 1', exact: true });
  await bookmark.focus();
  await page.keyboard.press('Enter');
  await expect(inspector.locator('[id="transcript-synthetic:0"]')).toBeFocused();
  await expect(inspector.getByText('Update the greeting in the synthetic demo.', { exact: true })).toBeVisible();
  const bounds = await inspector.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('transcript-export-preview', 'export previews conversation text before local save', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Export transcript', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: 'Export transcript', exact: true });
  await dialog.getByRole('button', { name: 'Build preview' }).click();
  await expect(dialog.getByRole('button', { name: 'Save reviewed HTML…' })).toBeDisabled();
  const preview = page.frameLocator('iframe[title="Exact transcript export preview"]');
  await expect(preview.locator('script,img,object,link,iframe')).toHaveCount(0);
  await expect(preview.getByText('Update the greeting in the synthetic demo.', { exact: true })).toBeVisible();
  await expect(preview.getByText('export const greeting = "Hello";', { exact: true })).toHaveCount(0);
});

visualTest('transcript-export-narrow', 'export inclusion changes require a new reviewed preview', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { view: 'codex', theme: 'dark' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Export transcript', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: 'Export transcript', exact: true });
  await dialog.getByRole('checkbox', { name: 'Tool calls and arguments' }).check();
  await dialog.getByRole('checkbox', { name: 'Tool results and errors' }).check();
  await dialog.getByRole('button', { name: 'Build preview' }).click();
  await expect(page.frameLocator('iframe').getByText('export const greeting = "Hello";', { exact: true })).toBeVisible();
  await dialog.getByRole('checkbox', { name: /I reviewed every/ }).check();
  await expect(dialog.getByRole('button', { name: 'Save reviewed HTML…' })).toBeEnabled();
  const bounds = await dialog.boundingBox();
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('organization-saved-search', 'organization saved search and tag management', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  const editor = page.getByRole('region', { name: 'Private session organization' });
  await editor.getByRole('button', { name: 'Edit organization' }).click();
  await editor.getByLabel('Pin this session').check();
  await editor.getByLabel('Tags (comma separated)').fill('review');
  await editor.getByLabel('Private note').fill('Synthetic local note.');
  await editor.getByRole('button', { name: 'Save organization' }).click();
  await expect(editor.getByText(/Pinned.*review.*Private note/)).toBeVisible();
  await page.getByText('Organize', { exact: true }).click();
  const toolbar = page.locator('[aria-label="Local session organization"]');
  await toolbar.getByLabel('Pinned sessions only').check();
  await toolbar.getByLabel('New search name').fill('Review work');
  await toolbar.getByRole('button', { name: 'Save current search' }).click();
  await toolbar.getByRole('combobox', { name: 'Saved search', exact: true }).selectOption({ label: 'Review work · summary · codex' });
  await expect(toolbar.getByRole('button', { name: 'Run saved search' })).toBeVisible();
  await expect(toolbar.getByText('Local organization saved.', { exact: true })).toBeVisible();
});

visualTest('organization-editor-narrow', 'private organization editor and keyboard at narrow width', async (page) => {
  await page.setViewportSize({ width: 800, height: 900 });
  await visit(page, { view: 'codex' });
  await expect(page.getByRole('button', { name: 'Filters', exact: true })).toBeVisible();
  await page.getByText('Organize', { exact: true }).click();
  await page.keyboard.press('Escape');
  await expect(page.locator('details[open] [aria-label="Local session organization"]')).toHaveCount(0);
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  const editor = page.getByRole('region', { name: 'Private session organization' });
  await editor.getByRole('button', { name: 'Edit organization' }).click();
  await editor.getByLabel('Pin this session').check();
  await editor.getByLabel('Tags (comma separated)').fill('review, follow-up');
  await editor.getByLabel('Private note').fill('Synthetic private note for this session only.');
  await editor.scrollIntoViewIfNeeded();
  await expect(editor.getByRole('button', { name: 'Discard changes' })).toBeVisible();
});

visualTest('organization-recovery-unavailable', 'recovered organization filters fail unavailable', async (page) => {
  await visit(page, { scenario: 'organization-recovered', view: 'codex' });
  await page.getByText('Organize', { exact: true }).click();
  const toolbar = page.locator('[aria-label="Local session organization"]');
  await expect(toolbar).toContainText('They were not reconstructed from source transcripts.');
  await toolbar.getByLabel('Pinned sessions only').check();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('alert').filter({ visible: true })).toContainText('Organization-filtered results are unavailable.');
});

visualTest('content-search-scopes', 'content search exposes explicit tool scope and exact source landing', async (page) => {
  await visit(page, { view: 'codex', theme: 'dark' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Search content', exact: true }).click();
  const search = page.getByRole('dialog', { name: 'Search session content' });
  await search.getByLabel('Find text').fill('greeting');
  await search.getByRole('button', { name: 'Search from start' }).click();
  await expect(search.getByText(/Matching records on this page: 1/)).toBeVisible();
  await search.getByLabel('Tool results and errors').check();
  await search.getByRole('button', { name: 'Search from start' }).click();
  await expect(search.getByText(/Matching records on this page: 2/)).toBeVisible();
});

visualTest('content-search-retained-narrow', 'missing source search shows separate retained coverage and exact field', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { scenario: 'content-search-retained', view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Search content', exact: true }).click();
  const search = page.getByRole('dialog', { name: 'Search session content' });
  await search.getByLabel('Find text').fill('greeting');
  await search.getByRole('button', { name: 'Search from start' }).click();
  await search.getByRole('button', { name: 'Search retained messages' }).click();
  await search.getByRole('button', { name: 'Open retained message · user message' }).click();
  await expect(search.getByRole('region', { name: 'Selected retained message' })).toBeFocused();
  await expect(search.getByText(/may overlap them/)).toBeVisible();
  const bounds = await search.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('content-search-across-narrow', 'cross-session search scopes results and opens an exact record at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { view: 'all', theme: 'dark' });
  await page.getByRole('button', { name: 'Search transcripts', exact: true }).click();
  const search = page.getByRole('dialog', { name: 'Search transcripts' });
  await search.getByLabel('Provider').selectOption('codex');
  await search.getByLabel('Find text').fill('greeting');
  await search.getByRole('button', { name: 'Search from start' }).click();
  await expect(search.getByRole('heading', { name: 'Matching sessions' })).toBeVisible();
  await expect(search.getByRole('article').first()).toContainText('Codex');
  const bounds = await search.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
  await search.getByRole('button', { name: 'Open source record · text' }).first().click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await expect(inspector.getByText('Update the greeting in the synthetic demo.', { exact: true })).toBeVisible();
  await expect(inspector.locator('[id="transcript-synthetic:0-block-0"]')).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(search).toBeVisible();
});

test('content search lands on a source record and Escape returns to the search without deselecting the session', async ({ page }) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Search content', exact: true }).click();
  const search = page.getByRole('dialog', { name: 'Search session content' });
  await search.getByLabel('Find text').fill('greeting');
  await search.getByRole('button', { name: 'Search from start' }).click();
  await search.getByRole('button', { name: 'Open source record · text' }).click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await expect(inspector.getByText('Update the greeting in the synthetic demo.', { exact: true })).toBeVisible();
  await expect(inspector.locator('[id="transcript-synthetic:0-block-0"]')).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(inspector).toHaveCount(0);
  await expect(search).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(search).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Search content', exact: true })).toBeVisible();
});

visualTest('handoff-reviewed-source', 'handoff selects source records and returns from exact inspection', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Prepare handoff', exact: true }).click();
  const handoff = page.getByRole('dialog', { name: 'Prepare handoff', exact: true });
  await expect(handoff.getByRole('button', { name: 'Build handoff preview' })).toBeDisabled();
  await handoff.getByRole('button', { name: 'Read source records' }).click();
  await handoff.getByRole('button', { name: 'Inspect exact source' }).first().click();
  const inspector = page.getByRole('dialog', { name: 'Transcript inspector' });
  await expect(inspector.getByText('Update the greeting in the synthetic demo.', { exact: true })).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(inspector).toHaveCount(0);
  await expect(handoff).toBeVisible();
  await handoff.getByRole('checkbox', { name: /Source record at byte/ }).first().check();
  await handoff.getByRole('textbox', { name: /User-written/ }).fill('Next: review the recorded greeting change.');
  await handoff.getByRole('button', { name: 'Build handoff preview' }).click();
  await expect(handoff.getByRole('button', { name: 'Copy reviewed handoff' })).toBeDisabled();
  const preview = page.frameLocator('iframe[title="Exact handoff HTML preview"]');
  await expect(preview.locator('script,img,object,link,iframe,a')).toHaveCount(0);
  await expect(preview.locator('pre')).toContainText('Update the greeting in the synthetic demo.');
  await handoff.getByRole('checkbox', { name: /I reviewed every/ }).check();
  await expect(handoff.getByRole('button', { name: 'Save reviewed handoff…' })).toBeEnabled();
});

visualTest('handoff-retained-narrow', 'handoff labels missing source and stays usable at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 800 });
  await visit(page, { scenario: 'content-search-retained', view: 'codex', theme: 'dark' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  await page.getByRole('button', { name: 'Prepare handoff', exact: true }).click();
  const handoff = page.getByRole('dialog', { name: 'Prepare handoff', exact: true });
  await handoff.getByRole('button', { name: 'Read source records' }).click();
  await expect(handoff.getByText(/Incomplete original source/)).toBeVisible();
  await handoff.getByRole('checkbox', { name: /Retained turn.*user_message/ }).first().check();
  await handoff.getByRole('button', { name: 'Build handoff preview' }).click();
  const bounds = await handoff.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
  await expect(handoff.getByRole('button', { name: 'Copy reviewed handoff' })).toBeDisabled();
  await handoff.getByRole('textbox', { name: /Exact handoff Markdown/ }).scrollIntoViewIfNeeded();
});

async function prepareCuratedPreview(page: Page): Promise<Locator> {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  const editor = page.getByRole('region', { name: 'Private session organization' });
  await editor.getByRole('button', { name: 'Edit organization' }).click();
  await editor.getByRole('combobox', { name: /^Task outcome/ }).selectOption('accepted');
  await editor.getByRole('button', { name: 'Save organization' }).click();
  await editor.getByRole('button', { name: 'Curate reviewed example' }).click();
  const dataset = page.getByRole('dialog', { name: 'Curated local examples' });
  await dataset.getByRole('checkbox', { name: /Record 1/ }).check();
  await dataset.getByLabel('Example name').fill('Synthetic greeting review');
  await dataset.getByLabel('Optional review rubric').fill('Preserve the requested greeting and explain the change.');
  await dataset.getByLabel('Also redact these exact phrases, one per line').fill('synthetic demo');
  await dataset.getByRole('button', { name: 'Build exact minimized preview' }).click();
  await expect(dataset.getByRole('region', { name: 'Exact curated example preview' })).toContainText('[review phrase redacted]');
  return dataset;
}

visualTest('curated-example-preview', 'exact minimized example requires explicit review before local persistence', async (page) => {
  await page.setViewportSize({ width: 1100, height: 1000 });
  const dataset = await prepareCuratedPreview(page);
  await expect(dataset.getByRole('button', { name: 'Add reviewed example' })).toBeDisabled();
  await dataset.getByRole('region', { name: 'Exact curated example preview' }).scrollIntoViewIfNeeded();
  await page.mouse.move(0, 0);
});

visualTest('curated-example-removal-narrow', 'narrow reviewed removal preserves content-free version history', async (page) => {
  await page.setViewportSize({ width: 500, height: 850 });
  const dataset = await prepareCuratedPreview(page);
  await dataset.getByRole('checkbox', { name: /I reviewed every included section/ }).check();
  await dataset.getByRole('button', { name: 'Add reviewed example' }).click();
  await dataset.locator('details summary').click();
  await dataset.getByRole('button', { name: 'Review removal of example 1' }).click();
  await dataset.getByRole('region', { name: 'Review example removal' }).scrollIntoViewIfNeeded();
  const bounds = await dataset.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
  await page.mouse.move(0, 0);
});

visualTest('human-outcomes-summary', 'explicit human outcomes show coverage and user-reported effort', async (page) => {
  await visit(page, { view: 'codex' });
  await page.getByRole('button', { name: /Select session Add dark mode toggle/ }).click();
  const editor = page.getByRole('region', { name: 'Private session organization' });
  await editor.getByRole('button', { name: 'Edit organization' }).click();
  await editor.getByRole('combobox', { name: /^Task outcome/ }).selectOption('accepted');
  await editor.getByLabel('User-reported repair minutes (optional)').fill('12');
  await editor.getByLabel('Accepted on first pass (explicit report)').selectOption('false');
  await editor.getByRole('button', { name: 'Save organization' }).click();
  await expect(editor.getByText(/Human: accepted/)).toBeVisible();
  await openAnalytics(page, 'Outcomes');
  const outcomes = page.getByLabel('Recorded task outcomes', { exact: true }).filter({ visible: true });
  await outcomes.locator('summary').click();
  await expect(outcomes).toContainText('0 / 1 explicitly reported');
  await expect(outcomes).toContainText('12 minutes');
  await outcomes.scrollIntoViewIfNeeded();
  await page.mouse.move(0, 0);
});

visualTest('human-outcomes-recovery', 'unrestored human ratings remain unavailable', async (page) => {
  await page.setViewportSize({ width: 800, height: 900 });
  await visit(page, { scenario: 'organization-recovered', view: 'codex' });
  await openAnalytics(page, 'Outcomes');
  const outcomes = page.getByLabel('Recorded task outcomes', { exact: true }).filter({ visible: true });
  await outcomes.locator('summary').click();
  await expect(outcomes).toContainText('Unrestored ratings are unavailable, not unrated');
  await outcomes.scrollIntoViewIfNeeded();
  await page.mouse.move(0, 0);
});

visualPanelTest('workflow-measurement-desktop', 'workflow measurement shows before and after evidence with unavailable human outcomes', async (page) => {
  await visit(page, { view: 'codex' });
  await openAnalytics(page, 'Changes & review');
  const panel = page.getByTestId('workflow-panel').filter({ visible: true });
  await panel.locator('summary').first().click();
  await expect(panel.getByText('Tool failure rate')).toBeVisible();
  await expect(panel.getByText('User correction rate')).toBeVisible();
  await expect(panel.getByText('Unavailable').first()).toBeVisible();
  await expect(panel.getByText(/This is a scenario, not measured or causal savings/)).toBeVisible();
  expect(await panel.locator('p').filter({ hasText: /Metrics v2/ }).textContent()).toContain('analyzer v2. Subagent');
  expect(await panel.locator('p').filter({ hasText: /This is a scenario/ }).textContent()).toContain('savings. Token');
  expect(await panel.getByRole('button', { name: /Review session evidence/ }).textContent()).toContain('evidence 1');
  return panel;
});

visualPanelTest('workflow-lifecycle-narrow', 'workflow finding lifecycle and comparison limits remain usable at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { view: 'codex' });
  await openAnalytics(page, 'Changes & review');
  const panel = page.getByTestId('workflow-panel').filter({ visible: true });
  await panel.locator('summary').first().click();
  await expect(panel.getByText('Tool failure rate')).toBeVisible();
  await panel.getByRole('button', { name: 'Record measurement' }).click();
  await expect(panel.getByRole('button', { name: 'Suppress finding' })).toBeVisible();
  await panel.getByRole('button', { name: 'Suppress finding' }).click();
  await expect(panel.getByRole('button', { name: 'Unsuppress finding' })).toBeVisible();
  await expect(panel.getByText(/observational comparison/)).toBeVisible();
  return panel;
});

visualPanelTest('workflow-action-preview-narrow', 'workflow remediation stays a reviewed dry run at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { view: 'codex' });
  await openAnalytics(page, 'Changes & review');
  const panel = page.getByTestId('workflow-panel').filter({ visible: true });
  await panel.locator('summary').first().click();
  await expect(panel.getByText('Tool failure rate')).toBeVisible();
  await panel.getByRole('button', { name: 'Record measurement' }).click();
  await panel.getByRole('button', { name: 'Preview future action' }).click();
  await expect(panel.getByText('Dry run only', { exact: false })).toBeVisible();
  await expect(panel.getByText(/Apply and undo are unavailable/)).toBeVisible();
  return panel;
});

visualPanelTest('quota-guard-preview-narrow', 'quota guard stays a reviewed dry run at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { view: 'codex' });
  const panel = await openQuotaPanel(page, 'quota-budgets-panel');
  await panel.getByRole('button', { name: 'Add budget' }).click();
  await panel.getByRole('button', { name: 'Save budget' }).click();
  await panel.getByRole('button', { name: 'Preview future guard' }).click();
  await expect(panel.getByText('Dry run only', { exact: false })).toBeVisible();
  await expect(panel.getByText(/Apply and undo are unavailable/)).toBeVisible();
  await panel.evaluate((element) => element.classList.add('bg-card'));
  return panel;
});

async function prepareOfflinePreview(page: Page): Promise<Locator> {
  const dataset=await prepareCuratedPreview(page);
  await dataset.getByRole('checkbox',{name:/I reviewed every included section/}).check();
  await dataset.getByRole('button',{name:'Add reviewed example'}).click();
  await dataset.getByRole('button',{name:'Compare frozen offline runs'}).click();
  const comparison=page.getByRole('dialog',{name:'Frozen offline comparisons'});
  await comparison.getByLabel('Comparison name').fill('Synthetic greeting comparison');
  await comparison.getByLabel('Outcome review rubric').fill('Human checks correctness and preserved greeting.');
  for(const id of ['a','b']) {
    await comparison.getByLabel(`Prompt identifier ${id}`,{exact:true}).fill(`greeting-${id}`);
    await comparison.getByLabel(`Prompt version ${id}`,{exact:true}).fill('1');
    await comparison.getByLabel(`Prompt text ${id}`,{exact:true}).fill(`Synthetic ${id}: preserve the requested greeting.`);
  }
  await comparison.getByRole('button',{name:'Build frozen comparison preview'}).click();
  await expect(comparison.getByRole('region',{name:'Exact offline comparison preview'})).toContainText('imported_offline');
  return comparison;
}

visualTest('offline-comparison-freeze-preview','frozen offline comparison requires review of minimized inputs and provenance',async(page)=>{
  await page.setViewportSize({width:1100,height:1000});
  const comparison=await prepareOfflinePreview(page);
  await expect(comparison.getByRole('button',{name:'Save reviewed frozen comparison'})).toBeDisabled();
  await comparison.getByRole('region',{name:'Exact offline comparison preview'}).scrollIntoViewIfNeeded();
  await page.mouse.move(0,0);
});

visualTest('offline-comparison-report-narrow','narrow imported comparison keeps raw dimensions and missing evidence visible',async(page)=>{
  await page.setViewportSize({width:500,height:900});
  const comparison=await prepareOfflinePreview(page);
  await comparison.getByRole('checkbox',{name:/I reviewed all included/}).check();
  await comparison.getByRole('button',{name:'Save reviewed frozen comparison'}).click();
  await comparison.getByLabel('Imported result JSON').fill(JSON.stringify([
    {case_id:1,variant:'a',status:'completed',output:'Synthetic accepted greeting',elapsed_ms:120,actual_cost_usd:0.03,tokens:null,quality:'accepted'},
    {case_id:1,variant:'b',status:'failed',output:'',elapsed_ms:80,actual_cost_usd:0.02,tokens:null,quality:null}
  ]));
  await comparison.getByRole('button',{name:'Build minimized import preview'}).click();
  await comparison.getByRole('checkbox',{name:/I reviewed all included/}).check();
  await comparison.getByRole('button',{name:'Save reviewed offline results'}).click();
  await expect(comparison.getByRole('region',{name:'Offline comparison report'})).toContainText('1 completed; 0 failed; 0 missing / 1');
  await expect(comparison.getByRole('region',{name:'Offline comparison report'})).toContainText('0 completed; 1 failed; 0 missing / 1');
  await comparison.getByRole('region',{name:'Offline comparison report'}).scrollIntoViewIfNeeded();
  await expect(comparison.getByRole('button',{name:'Close comparisons'})).toBeVisible();
  const bounds=await comparison.boundingBox();expect(bounds!.x).toBeGreaterThanOrEqual(0);expect(bounds!.x+bounds!.width).toBeLessThanOrEqual(500);
  await page.mouse.move(0,0);
});

visualTest('provider-status-opt-in', 'public provider status keeps incident and unavailable evidence separate', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Provider service status' });
  const consent = section.getByRole('checkbox', { name: 'Check public provider service status' });
  await expect(consent).not.toBeChecked();
  await consent.check();
  await expect(section.getByText('Minor incident', { exact: true })).toBeVisible();
  await expect(section.getByText(/This is not a current reading/)).toBeVisible();
  await expect(section.getByText('Unavailable · no supported public source')).toBeVisible();
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
});

visualTest('provider-status-narrow', 'public status opt-out remains usable at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 900 });
  await visit(page, { view: 'settings', theme: 'dark' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Provider service status' });
  const consent = section.getByRole('checkbox', { name: 'Check public provider service status' });
  await consent.check();
  await expect(section.getByText('Rate limited; waiting before retry.')).toBeVisible();
  await consent.uncheck();
  await expect(section.getByText(/Public status checks are off/)).toBeVisible();
  await expect(section.getByText('Minor incident', { exact: true })).toHaveCount(0);
  await consent.check();
  await expect(section.getByText('Minor incident', { exact: true })).toBeVisible();
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
  const bounds = await section.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('attention-observations', 'attention opt-in preserves unknown and source evidence', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Agent attention' });
  await expect(section.getByRole('checkbox', { name: 'Input requested' })).not.toBeChecked();
  await section.getByRole('checkbox', { name: 'Input requested' }).check();
  await section.getByRole('button', { name: 'Save attention preferences' }).click();
  await expect(section.getByText(/Session 01234567 · waiting/)).toBeVisible();
  await expect(section.getByText(/Session fedcba98 · unknown/)).toBeVisible();
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
});

visualTest('attention-narrow', 'attention matching and disabling remain usable at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 900 });
  await visit(page, { view: 'settings', theme: 'dark' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Agent attention' });
  await section.getByRole('checkbox', { name: 'Tool failed' }).check();
  await section.getByLabel('Tool category').selectOption('command');
  await section.getByRole('button', { name: 'Save attention preferences' }).click();
  await expect(section.getByText(/Only new observations can notify/)).toBeVisible();
  await section.getByRole('checkbox', { name: 'Tool failed' }).uncheck();
  await section.getByRole('button', { name: 'Save attention preferences' }).click();
  await expect(section.getByText('Most recent transcript evidence')).toHaveCount(0);
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
  const bounds = await section.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0); expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(500);
});

visualTest('ambient-shared-policy', 'shared quiet hours and opt-in categories', async (page) => {
  await visit(page, { view: 'settings' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Shared alerts' });
  await section.getByRole('checkbox', { name: 'Enable shared alerts', exact: true }).check();
  await section.getByRole('checkbox', { name: /Quiet hours/ }).check();
  await section.getByRole('button', { name: 'Save shared policy' }).click();
  await expect(section.getByText(/Shared alert policy saved/)).toBeVisible();
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
});
visualTest('ambient-recent-narrow', 'bounded recent alerts and evidence at narrow width', async (page) => {
  await page.setViewportSize({ width: 500, height: 900 });
  await visit(page, { view: 'settings', scenario: 'ambient-recent', theme: 'dark' });
  await openSettingsSection(page, 'alerts');
  const section = page.getByRole('region', { name: 'Shared alerts' });
  await expect(section.getByText(/Public provider incident observed/)).toBeVisible();
  await section.evaluate(element => element.scrollIntoView({ block: 'start' }));
});

visualPanelTest('live-account-alerts-narrow', 'exact approved account rules stay opt-in at narrow width', async (page) => {
  await page.setViewportSize({ width: 520, height: 900 });
  await visit(page, { view: 'codex', scenario: 'live-account-alerts' });
  const panel = await openQuotaPanel(page, 'live-account-alerts');
  const options = panel.getByRole('combobox', { name: 'Approved account and window' });
  await expect(options.getByRole('option', { name: /Synthetic work account/ }).first()).toBeAttached();
  await options.selectOption({ index: 1 });
  await expect(panel.getByRole('checkbox', { name: 'Enable this new account rule' })).not.toBeChecked();
  await panel.getByRole('button', { name: 'Add account rule' }).click();
  await expect(panel.getByRole('button', { name: 'Enable account rule' })).toBeVisible();
  await expect(panel).toContainText('300 min');
  await panel.evaluate(element => element.classList.add('bg-card'));
  return panel;
});

assertManifestCasesAreRegistered();

test('provider mode round trips preserve selection and analytics disclosure', async ({ page }) => {
  await visit(page, { view: 'codex' });
  const row = page.getByRole('button', { name: /Select session Add dark mode toggle/ });
  await row.click();
  await openAnalytics(page, 'Changes & review');
  const workflow = page.getByTestId('workflow-panel').filter({ visible: true });
  await workflow.locator(':scope > summary').click();
  await expect(workflow).toHaveAttribute('open', '');
  await page.getByRole('button', { name: 'Claude Code', exact: true }).click();
  await expect(page.getByTestId('session-grid-region').filter({ visible: true })).toBeVisible();
  await page.getByRole('button', { name: 'Codex', exact: true }).click();
  await expect(workflow).toBeVisible();
  await expect(workflow).toHaveAttribute('open', '');
  await page.getByRole('button', { name: 'Sessions', exact: true }).filter({ visible: true }).click();
  await expect(page.locator('#session-detail-pane').filter({ visible: true })).toBeVisible();
  await expect(page.locator('#session-detail-pane').filter({ visible: true })).toContainText('Add dark mode toggle');
});

test('short workspace retains actual grid, detail and analytics scrolling across navigation', async ({ page }) => {
  await page.setViewportSize({ width: 1236, height: 500 });
  await visit(page);
  await page.goto('/?visualScenario=default&stress=550');
  await page.getByRole('button', { name: 'Codex', exact: true }).click();
  const grid = page.getByTestId('session-grid-region').filter({ visible: true });
  await grid.getByRole('button', { name: /^Select session / }).first().click();
  const viewport = grid.getByRole('columnheader').first().locator('../..');
  const detail = page.locator('#session-detail-pane [aria-label="Session details"] > div.overflow-y-auto');
  await expect(detail).toBeVisible();
  await page.clock.runFor(500);
  await viewport.evaluate(element => { element.scrollTop = 1200; });
  await detail.evaluate(element => { element.scrollTop = 120; });
  const gridScroll = await viewport.evaluate(element => element.scrollTop);
  const detailScroll = await detail.evaluate(element => element.scrollTop);
  expect(gridScroll).toBeGreaterThan(100);
  expect(detailScroll).toBeGreaterThan(50);
  await openAnalytics(page);
  const analytics = page.locator('[data-analytics-group="usage"]').filter({ visible: true });
  await page.clock.runFor(500);
  await analytics.evaluate(element => { element.scrollTop = 180; });
  const analyticsScroll = await analytics.evaluate(element => element.scrollTop);
  expect(analyticsScroll).toBeGreaterThan(50);
  await page.getByRole('button', { name: 'Claude Code', exact: true }).click();
  await page.getByRole('button', { name: 'Codex', exact: true }).click();
  await expect(analytics).toBeVisible();
  await page.clock.runFor(500);
  expect(await analytics.evaluate(element => element.scrollTop)).toBe(analyticsScroll);
  await page.getByRole('button', { name: 'Sessions', exact: true }).filter({ visible: true }).click();
  expect(await viewport.evaluate(element => element.scrollTop)).toBe(gridScroll);
  expect(await detail.evaluate(element => element.scrollTop)).toBe(detailScroll);
});

test('large project inventory keeps hidden draft state and complete merge destinations', async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 500 });
  await visit(page);
  await page.goto('/?visualScenario=default&projectInventory=120');
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await openSettingsSection(page, 'projects');
  const search = page.getByRole('searchbox', { name: 'Search projects' });
  await expect(page.getByText('120 of 120 projects', { exact: true })).toBeVisible();
  await search.fill('Inventory 119');
  await expect(page.getByText('1 of 120 projects', { exact: true })).toBeVisible();
  const fallback = page.getByText('Inventory 119', { exact: true });
  await expect(fallback).toBeVisible();
  await fallback.locator('..').locator('..').getByRole('button', { name: 'Rename', exact: true }).click();
  await page.getByLabel('Local label', { exact: true }).fill('Unsaved inventory label');
  await search.fill('Inventory 000');
  await expect(page.getByLabel('Local label', { exact: true })).toHaveCount(0);
  await search.fill('Inventory 119');
  await expect(page.getByLabel('Local label', { exact: true })).toHaveValue('Unsaved inventory label');
  await page.getByRole('button', { name: 'Cancel', exact: true }).click();
  await fallback.locator('..').locator('..').getByRole('button', { name: 'Merge…', exact: true }).click();
  const destination = page.getByRole('combobox', { name: 'Show Inventory 119 under' });
  await expect(destination.locator('option')).toHaveCount(120);
  await destination.selectOption('repo:inventory-0');
  await search.fill('Inventory 000');
  await search.fill('Inventory 119');
  await expect(destination).toHaveValue('repo:inventory-0');
  await expect(destination.locator('option')).toHaveCount(120);
  await search.fill('');
  const lastRepository = page.locator('span').filter({ hasText: /^Inventory 118$/ });
  await lastRepository.scrollIntoViewIfNeeded();
  await expect(lastRepository).toBeInViewport();
});

test('native narrow details close on Escape and return focus to the selected row', async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 600 });
  await visit(page, { view: 'codex' });
  const row = page.getByRole('button', { name: /Select session Add dark mode toggle/ });
  await row.focus();
  await row.press('Enter');
  const dialog = page.getByRole('dialog', { name: 'Session details' });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole('button', { name: /Close/ }).first()).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(row).toBeFocused();
});

test('visual manifest covers every registered top-level view in light and dark', () => {
  // Mirrors the dev-mock `list_providers` fixture (see src/dev-mock.ts) since
  // tabs are generated from provider descriptors rather than a static list.
  const registeredIds = appViews([
    { id: 'codex', display_name: 'Codex', archived_sources: true, session_index: true },
    { id: 'claude_code', display_name: 'Claude Code', archived_sources: false, session_index: false },
  ]).map((view) => view.id).sort();
  const expectedIds = primaryViews.map((view) => view.id).sort();
  expect(registeredIds).toEqual(expectedIds);
});

