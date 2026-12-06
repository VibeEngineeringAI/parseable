import { test, expect, type Page } from '@playwright/test';
// Tester's adversarial checks for the records-first histogram: out-of-order
// answers, refresh and hide/show while requests are in flight, and limit changes.
const startTime = '2026-10-12T12:00:00.000Z',
  endTime = '2026-10-12T13:00:00.000Z';
const view = (extra = {}) => ({
  version: 1,
  dataset: 'events',
  range: { startTime, endTime },
  search: 'alpha',
  expression: { combinator: 'and', groups: [] },
  columns: ['p_timestamp', 'message'],
  timezone: 'UTC',
  limit: 100,
  wrap: false,
  showHistogram: true,
  ...extra,
});
const url = (state: ReturnType<typeof view>) =>
  `/logs/explore/events?${new URLSearchParams({ logView: JSON.stringify(state) })}`;
type Query = { query: string; startTime: string; endTime: string };
type Term = {
  /** rows that match; the records query returns up to LIMIT of them */
  matches: number;
  /** what the n-th DATE_BIN query answers (defaults to matches) */
  histogram?: number | ((n: number) => number);
  /** delay of the records answer */
  recordsDelay?: number;
  /** delay of the histogram answer */
  histogramDelay?: number;
};
const isHistogram = (q: Query) => q.query.includes('DATE_BIN');

async function mocked(page: Page, terms: Record<string, Term>) {
  const queries: Query[] = [];
  const aborted: Query[] = [];
  const gates = new Map<string, () => void>();
  const gate = (name: string) => new Promise<void>((resolve) => gates.set(name, resolve));
  const holds: Record<string, Promise<void> | undefined> = {};
  const histogramCalls: Record<string, number> = {};
  page.on('requestfailed', (request) => {
    if (request.url().endsWith('/query')) aborted.push(request.postDataJSON() as Query);
  });
  await page.route('**/api/v1/**', async (route) => {
    const request = route.request(),
      path = new URL(request.url()).pathname;
    if (path.endsWith('/logstream')) return route.fulfill({ json: [{ name: 'events' }] });
    if (path.endsWith('/schema'))
      return route.fulfill({ json: { fields: [{ name: 'p_timestamp' }, { name: 'message' }] } });
    if (path.endsWith('/info')) return route.fulfill({ json: { timePartition: 'p_timestamp' } });
    if (path.endsWith('/filters')) return route.fulfill({ json: [] });
    if (!path.endsWith('/query')) return route.fulfill({ json: {} });
    const body = request.postDataJSON() as Query;
    queries.push(body);
    // Longest term name first so 'alpha' is not read as 'alp'.
    const name =
      Object.keys(terms)
        .sort((a, b) => b.length - a.length)
        .find((term) => body.query.includes(`%${term}%`)) ?? '';
    const term = terms[name];
    const kind = isHistogram(body) ? 'histogram' : 'records';
    const call =
      kind === 'histogram' ? (histogramCalls[name] = (histogramCalls[name] ?? 0) + 1) : 0;
    const hold = holds[`${kind}:${name}`];
    if (hold) await hold;
    const delay = kind === 'histogram' ? term.histogramDelay : term.recordsDelay;
    if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
    try {
      if (kind === 'histogram')
        return await route.fulfill({
          json: [
            {
              bucket_start: body.startTime,
              count:
                typeof term.histogram === 'function'
                  ? term.histogram(call)
                  : (term.histogram ?? term.matches),
            },
          ],
        });
      const limit = Number(/LIMIT (\d+)/.exec(body.query)?.[1]);
      return await route.fulfill({
        json: Array.from({ length: Math.min(limit, term.matches) }, (_, index) => ({
          p_timestamp: '2026-10-12T12:30:00.000',
          message: `${name} ${index}`,
        })),
      });
    } catch {
      /* the page aborted the request */
    }
  });
  return {
    queries,
    aborted,
    /** hold `kind:term` answers until the returned function is called */
    hold(key: string) {
      holds[key] = gate(key);
      return () => {
        gates.get(key)?.();
        holds[key] = undefined;
      };
    },
  };
}
const histogram = (page: Page) => page.getByRole('region', { name: 'Histogram totals' });
const total = (page: Page, n: number) =>
  histogram(page).getByText(`${n.toLocaleString()} matching events`, { exact: true });

test('a slow answer for an earlier search never replaces the latest histogram', async ({
  page,
}) => {
  // 'alp' holds every match (derived, 7) but its records answer arrives late;
  // 'alpha' fills the limit and needs the server histogram (731).
  const m = await mocked(page, { alp: { matches: 7 }, alpha: { matches: 731 } });
  const releaseAlp = m.hold('records:alp');
  await page.goto(url(view({ search: 'alp' })));
  await expect(histogram(page).getByText('Loading data…')).toBeVisible();
  await page.getByRole('textbox', { name: 'Search messages' }).fill('alpha');
  await expect(total(page, 731)).toBeVisible();
  releaseAlp();
  await page.waitForTimeout(400);
  await expect(total(page, 731)).toBeVisible();
  await expect(total(page, 7)).toHaveCount(0);
  await expect(
    page.getByRole('heading', { name: '100 records loaded of 731 matching' }),
  ).toBeVisible();
});

test('refresh while the histogram query is in flight drops the stale answer', async ({ page }) => {
  const m = await mocked(page, { alpha: { matches: 731, histogram: (n) => n * 111 } });
  const releaseFirst = m.hold('histogram:alpha');
  await page.goto(url(view()));
  await expect.poll(() => m.queries.filter(isHistogram).length).toBe(1);
  // New bounds: the stale request must be cancelled and never shown.
  await page.getByRole('button', { name: 'Refresh logs' }).click();
  releaseFirst();
  await expect.poll(() => m.queries.filter(isHistogram).length).toBe(2);
  await expect(total(page, 222)).toBeVisible();
  await page.waitForTimeout(300);
  await expect(total(page, 111)).toHaveCount(0);
  // An absolute range keeps its bounds strings; the page cancelled the first request.
  expect(m.aborted.filter(isHistogram).length).toBeGreaterThanOrEqual(1);
});

test('refresh of a full search starts the histogram with the records (sticky) and keeps it', async ({
  page,
}) => {
  const m = await mocked(page, { alpha: { matches: 731, recordsDelay: 300 } });
  await page.goto(url(view()));
  await expect(total(page, 731)).toBeVisible();
  const before = m.queries.length;
  await page.getByRole('button', { name: 'Refresh logs' }).click();
  // Both requests are issued before the (slow) records answer arrives.
  await expect.poll(() => m.queries.slice(before).filter(isHistogram).length).toBe(1);
  expect(m.queries.slice(before).filter((q) => !isHistogram(q))).toHaveLength(1);
  await expect(total(page, 731)).toBeVisible();
});

test('hide and show while the histogram query is in flight reuse that request', async ({
  page,
}) => {
  const m = await mocked(page, { alpha: { matches: 731 } });
  const release = m.hold('histogram:alpha');
  await page.goto(url(view()));
  await expect.poll(() => m.queries.filter(isHistogram).length).toBe(1);
  await page.getByRole('button', { name: 'Hide histogram' }).click();
  await page.getByRole('button', { name: 'Show histogram' }).click();
  await page.getByRole('button', { name: 'Hide histogram' }).click();
  release();
  await page.getByRole('button', { name: 'Show histogram' }).click();
  await expect(total(page, 731)).toBeVisible();
  expect(m.queries.filter(isHistogram)).toHaveLength(1);
});

test('a smaller limit keeps the histogram derived from complete rows (no query)', async ({
  page,
}) => {
  const m = await mocked(page, { alpha: { matches: 731, histogram: 999 } });
  await page.goto(url(view({ limit: 1000 })));
  await expect(total(page, 731)).toBeVisible();
  await page.getByRole('combobox', { name: 'Result limit' }).selectOption('100');
  await expect(
    page.getByRole('heading', { name: '100 records loaded of 731 matching' }),
  ).toBeVisible();
  await page.waitForTimeout(350);
  expect(m.queries.filter(isHistogram)).toHaveLength(0);
});

test('typing quickly sends records queries only for settled searches and one histogram', async ({
  page,
}) => {
  const m = await mocked(page, {
    '': { matches: 9000 },
    a: { matches: 5000 },
    al: { matches: 4000 },
    alp: { matches: 3000 },
    alph: { matches: 2000 },
    alpha: { matches: 731 },
  });
  await page.goto(url(view({ search: '' })));
  const box = page.getByRole('textbox', { name: 'Search messages' });
  await box.pressSequentially('alpha', { delay: 40 });
  await expect(total(page, 731)).toBeVisible();
  await page.waitForTimeout(350);
  const histograms = m.queries.filter(isHistogram).filter((q) => q.query.includes('%al'));
  expect(histograms.map((q) => /%(\w+)%/.exec(q.query)?.[1])).toEqual(['alpha']);
});

// Regression the implementer noted: with the histogram hidden and the records at
// their LIMIT, the heading now says only "100 records loaded", which reads as
// "100 matches". Suggested fix: say the limit was reached (no extra scan).
test('a hidden histogram with a full page still says more records match', async ({ page }) => {
  await mocked(page, { alpha: { matches: 731 } });
  await page.goto(url(view({ showHistogram: false })));
  await expect(page.getByRole('heading', { name: /^100 records loaded/ })).toBeVisible();
  await expect(page.getByRole('heading', { name: /^100 records loaded/ })).toHaveText(
    /limit|more|\+|of 731/i,
  );
});
