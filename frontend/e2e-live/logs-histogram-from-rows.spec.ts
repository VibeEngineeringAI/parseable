import { test, expect, type Page } from '@playwright/test';

// Real-server check of the records-first histogram on an existing dataset.
// PARSEABLE_LIVE_URL=<UI origin> PARSEABLE_LIVE_HIST_DATASET=ps
// PARSEABLE_LIVE_HIST_START/END=<absolute window> PARSEABLE_LIVE_HIST_RARE/COMMON=<terms>
const live = process.env.PARSEABLE_LIVE_URL;
const dataset = process.env.PARSEABLE_LIVE_HIST_DATASET;
const username = process.env.PARSEABLE_LIVE_USERNAME || 'frontend-smoke',
  password = process.env.PARSEABLE_LIVE_PASSWORD || 'local-smoke-password';
const startTime = process.env.PARSEABLE_LIVE_HIST_START ?? '',
  endTime = process.env.PARSEABLE_LIVE_HIST_END ?? '';
const headers = {
  Authorization: `Basic ${Buffer.from(`${username}:${password}`).toString('base64')}`,
};
test.skip(!live || !dataset, 'Set PARSEABLE_LIVE_URL and PARSEABLE_LIVE_HIST_DATASET to opt in.');

const view = (search: string, limit: number) => ({
  version: 1,
  dataset,
  range: { startTime, endTime },
  search,
  expression: { combinator: 'and', groups: [] },
  columns: ['p_timestamp', 'message'],
  timezone: 'UTC',
  limit,
  wrap: false,
  showHistogram: true,
});
async function signIn(page: Page, path: string) {
  await page.goto(`/login?next=${encodeURIComponent(path)}`);
  await page.getByLabel('Username', { exact: true }).fill(username);
  await page.getByLabel('Password', { exact: true }).fill(password);
  await page.getByRole('button', { name: 'Login', exact: true }).click();
}

for (const [label, term, limit] of [
  ['rare', process.env.PARSEABLE_LIVE_HIST_RARE ?? 'needle_35000', 100],
  ['common', process.env.PARSEABLE_LIVE_HIST_COMMON ?? 'beta', 100],
] as const) {
  test(`${label} term: histogram total equals COUNT(*) on the real server`, async ({
    page,
    request,
  }) => {
    const literal = term.replaceAll('\\', '\\\\').replaceAll('%', '\\%').replaceAll('_', '\\_');
    const count = await request.post('/api/v1/query', {
      headers,
      data: {
        query: `SELECT COUNT(*) AS c FROM "${dataset}" WHERE CAST("message" AS VARCHAR) ILIKE '%${literal}%' ESCAPE '\\' AND p_timestamp >= TIMESTAMP '${startTime}' AND p_timestamp < TIMESTAMP '${endTime}'`,
        startTime,
        endTime,
      },
    });
    const expected = ((await count.json()) as { c: number }[])[0].c;
    const sent: string[] = [];
    page.on('request', (r) => {
      if (r.url().endsWith('/api/v1/query')) sent.push(String(r.postDataJSON()?.query));
    });
    const path = `/logs/explore/${dataset}?${new URLSearchParams({ logView: JSON.stringify(view(term, limit)) })}`;
    await signIn(page, path);
    const region = page.getByRole('region', { name: 'Histogram totals' });
    await expect(
      region.getByText(`${expected.toLocaleString()} matching events`, { exact: true }),
    ).toBeVisible({ timeout: 30_000 });
    await page.waitForTimeout(500);
    const histograms = sent.filter((q) => q.includes('DATE_BIN'));
    expect(histograms).toHaveLength(expected < limit ? 0 : 1);
    console.log(label, { expected, queries: sent.length, histograms: histograms.length });
  });
}
