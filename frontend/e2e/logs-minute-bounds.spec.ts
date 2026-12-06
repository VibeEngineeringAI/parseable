import { expect, test, type Page } from '@playwright/test';
// The server truncates a past end that is not on a whole minute, which drops
// the files of that minute. The Logs page filters the exact range in SQL and
// sends whole-minute body bounds so the last partial minute is still scanned.
type Query = { query: string; startTime: string; endTime: string };
const view = (startTime: string, endTime: string) => ({
  version: 1,
  dataset: 'events',
  range: { startTime, endTime },
  search: '',
  expression: { combinator: 'and', groups: [] },
  columns: ['p_timestamp', 'message'],
  timezone: 'UTC',
  limit: 100,
  wrap: false,
  showHistogram: true,
});
async function fixture(page: Page) {
  const queries: Query[] = [];
  await page.route('**/api/v1/**', async (route) => {
    const request = route.request(),
      path = new URL(request.url()).pathname;
    if (path.endsWith('/logstream')) return route.fulfill({ json: [{ name: 'events' }] });
    if (path.endsWith('/info')) return route.fulfill({ json: { timePartition: 'p_timestamp' } });
    if (path.endsWith('/schema'))
      return route.fulfill({
        json: { fields: ['p_timestamp', 'message'].map((name) => ({ name })) },
      });
    if (path.endsWith('/filters')) return route.fulfill({ json: [] });
    if (path.endsWith('/query')) {
      const body = request.postDataJSON() as Query;
      queries.push(body);
      const origin = /TIMESTAMP '([^']+)'\) AS "bucket_start"/.exec(body.query)?.[1];
      return route.fulfill({
        json: origin
          ? [{ bucket_start: origin, count: 42 }]
          : // A full page (the view's limit), so the histogram comes from
            // the server rather than from the rows.
            Array.from({ length: 100 }, () => ({
              p_timestamp: '2026-12-06T03:32:10.000Z',
              message: 'last minute',
            })),
      });
    }
    return route.fulfill({ json: {} });
  });
  return queries;
}
async function load(page: Page, startTime: string, endTime: string) {
  const queries = await fixture(page);
  await page.goto(
    `/logs/explore/events?${new URLSearchParams({ logView: JSON.stringify(view(startTime, endTime)) })}`,
  );
  await expect(page.getByText('42 matching events', { exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: /100 records/ })).toBeVisible();
  const rows = queries.find((q) => q.query.startsWith('SELECT *'))!,
    histogram = queries.find((q) => q.query.includes('DATE_BIN'))!;
  const href = await page.getByRole('link', { name: 'Open in SQL editor' }).getAttribute('href');
  return { rows, histogram, link: new URL(href!, 'http://localhost').searchParams };
}

test('mid-minute bounds: SQL keeps the exact range, the body covers whole minutes', async ({
  page,
}) => {
  const { rows, histogram, link } = await load(
    page,
    '2026-12-06T03:31:30.250Z',
    '2026-12-06T03:32:59.999Z',
  );
  const exact = `"p_timestamp" >= TIMESTAMP '2026-12-06T03:31:30.250Z' AND "p_timestamp" < TIMESTAMP '2026-12-06T03:32:59.999Z'`;
  for (const query of [rows, histogram]) {
    expect(query.query).toContain(exact);
    expect(query.startTime).toBe('2026-12-06T03:31:00.000Z');
    expect(query.endTime).toBe('2026-12-06T03:33:00.000Z');
  }
  // The SQL editor handoff runs the same exact SQL, so it gets the same body bounds.
  expect(link.get('query')).toBe(rows.query);
  expect(link.get('start')).toBe('2026-12-06T03:31:00.000Z');
  expect(link.get('end')).toBe('2026-12-06T03:33:00.000Z');
});

test('whole-minute bounds are sent unchanged', async ({ page }) => {
  const startTime = '2026-12-06T03:31:00.000Z',
    endTime = '2026-12-06T03:33:00.000Z';
  const { rows, histogram, link } = await load(page, startTime, endTime);
  for (const query of [rows, histogram]) {
    expect(query.startTime).toBe(startTime);
    expect(query.endTime).toBe(endTime);
  }
  expect(link.get('start')).toBe(startTime);
  expect(link.get('end')).toBe(endTime);
});
