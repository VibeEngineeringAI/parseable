import { test, expect, type Page } from '@playwright/test';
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
const histogramQueries = (queries: Query[]) => queries.filter((q) => q.query.includes('DATE_BIN'));

// `matches` is the number of rows that match the search; the records query
// returns up to its LIMIT of them. `hold` keeps a search's records pending
// until `release` answers them with `status`.
async function mocked(page: Page, matches: Record<string, number>, hold?: string) {
  const queries: Query[] = [];
  let release: (status: number) => void = () => {};
  const held = new Promise<number>((resolve) => (release = resolve));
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
    const term = Object.keys(matches).find((name) => body.query.includes(name)) ?? '';
    if (body.query.includes('DATE_BIN'))
      return route.fulfill({ json: [{ bucket_start: body.startTime, count: matches[term] }] });
    if (term === hold) {
      const status = await held;
      if (status !== 200) return route.fulfill({ status, body: 'Records unavailable' });
    }
    const limit = Number(/LIMIT (\d+)/.exec(body.query)?.[1]);
    return route.fulfill({
      json: Array.from({ length: Math.min(limit, matches[term]) }, (_, index) => ({
        p_timestamp: '2026-10-12T12:30:00.000',
        message: `${term} ${index}`,
      })),
    });
  });
  return { queries, release };
}
const histogram = (page: Page) => page.getByRole('region', { name: 'Histogram totals' });

test('records that hold every match give the histogram without a second scan', async ({ page }) => {
  const { queries } = await mocked(page, { alpha: 42 });
  await page.goto(url(view()));
  await expect(histogram(page).getByText('42 matching events', { exact: true })).toBeVisible();
  await expect(
    page.getByRole('heading', { name: '42 records loaded of 42 matching' }),
  ).toBeVisible();
  await page.waitForTimeout(350);
  expect(histogramQueries(queries)).toHaveLength(0);
});

test('records that fill the limit run the histogram query once', async ({ page }) => {
  const { queries } = await mocked(page, { alpha: 731 });
  await page.goto(url(view()));
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toBeVisible();
  // A larger limit reloads the records, not the histogram of the same search.
  await page.getByRole('combobox', { name: 'Result limit' }).selectOption('1000');
  await expect(
    page.getByRole('heading', { name: /731 records loaded of 731 matching/ }),
  ).toBeVisible();
  expect(histogramQueries(queries)).toHaveLength(1);
});

test('a hidden histogram sends no query and loads when shown again', async ({ page }) => {
  const { queries } = await mocked(page, { alpha: 731 });
  await page.goto(url(view({ showHistogram: false })));
  await expect(page.getByRole('heading', { name: '100 records loaded' })).toBeVisible();
  await page.waitForTimeout(350);
  expect(histogramQueries(queries)).toHaveLength(0);
  await expect(histogram(page)).toHaveCount(0);
  await page.getByRole('button', { name: 'Show histogram' }).click();
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Hide histogram' }).click();
  await page.getByRole('button', { name: 'Show histogram' }).click();
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toBeVisible();
  expect(histogramQueries(queries)).toHaveLength(1);
});

test('a pending or failed search never shows the previous histogram', async ({ page }) => {
  const { queries, release } = await mocked(page, { alpha: 731, beta: 5 }, 'beta');
  await page.goto(url(view()));
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toBeVisible();
  await page.getByRole('textbox', { name: 'Search messages' }).fill('beta');
  await expect(histogram(page).getByText('Loading data…')).toBeVisible();
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toHaveCount(0);
  await page.waitForTimeout(350);
  expect(histogramQueries(queries).filter((q) => q.query.includes('beta'))).toHaveLength(0);
  // The records fail: the histogram asks the server for this search instead.
  release(503);
  await expect(histogram(page).getByText('5 matching events', { exact: true })).toBeVisible();
  await expect(histogram(page).getByText('731 matching events', { exact: true })).toHaveCount(0);
});
