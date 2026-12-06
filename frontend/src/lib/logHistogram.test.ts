import { describe, expect, it } from 'vitest';
import {
  histogramFromRows,
  loadHistogram,
  releaseHistogram,
  serverTimestampMillis,
  type HistogramRequest,
  type HistogramStore,
} from './logHistogram';
import {
  HISTOGRAM_BUCKETS,
  buildExplorerQuery,
  buildHistogramQuery,
  compileLogCriteria,
  histogramBuckets,
  histogramGeometry,
  type Bounds,
  type LogFilterExpression,
} from './logQuery';
import { executeDemoQuery } from './demo';
import type { LogRecord, QueryRequest } from './types';

// Deterministic PRNG (mulberry32) so a failing case can be replayed from its seed.
function prng(seed: number) {
  let state = seed >>> 0;
  const next = () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const int = (lo: number, hi: number) => lo + Math.floor(next() * (hi - lo + 1));
  return { next, int, pick: <T>(items: readonly T[]) => items[int(0, items.length - 1)] };
}

// ---- Model of the server, from the SQL the page sends ----------------------
// `WHERE ts >= TIMESTAMP start AND ts < TIMESTAMP end`, then
// `DATE_BIN(INTERVAL 'n milliseconds', ts, TIMESTAMP start)` and `COUNT(*) GROUP BY`.
// DATE_BIN follows datafusion-functions 55 `date_bin_nanos_interval` and
// `compute_distance`: the value is scaled to nanoseconds, binned against the
// origin with Rust's truncating `%`, then scaled back with truncating `/`.
// Each bucket is printed the way the server's JSON encoder prints an Arrow
// `Timestamp(unit, None)`: chrono's NaiveDateTime Debug form, with 0, 3, 6 or 9
// fraction digits, or RFC 3339 with `Z` for a UTC-zoned column.
type Unit = 'ms' | 'us' | 'ns';
const NANOS: Record<Unit, bigint> = { ms: 1_000_000n, us: 1_000n, ns: 1n };
const MILLI = 1_000_000n;

function arrowTimestamp(value: bigint, unit: Unit, zoned = false): string {
  const nanos = value * NANOS[unit];
  const seconds =
    nanos >= 0n ? nanos / 1_000_000_000n : -((-nanos + 999_999_999n) / 1_000_000_000n);
  const fraction = Number(nanos - seconds * 1_000_000_000n);
  const whole = new Date(Number(seconds) * 1000).toISOString().slice(0, 19);
  const digits =
    fraction === 0
      ? ''
      : fraction % 1_000_000 === 0
        ? `.${String(fraction / 1_000_000).padStart(3, '0')}`
        : fraction % 1_000 === 0
          ? `.${String(fraction / 1_000).padStart(6, '0')}`
          : `.${String(fraction).padStart(9, '0')}`;
  return `${whole}${digits}${zoned ? 'Z' : ''}`;
}

function serverHistogramRows(values: bigint[], unit: Unit, bounds: Bounds): LogRecord[] {
  const { start, end, interval } = histogramGeometry(bounds);
  const origin = BigInt(start) * MILLI,
    upper = BigInt(end) * MILLI,
    stride = BigInt(interval) * MILLI;
  const counts = new Map<bigint, number>();
  for (const value of values) {
    const source = value * NANOS[unit];
    if (!(source >= origin && source < upper)) continue;
    const diff = source - origin;
    let delta = diff - (diff % stride);
    if (diff < 0n && stride > 1n && delta !== diff) delta -= stride;
    const bucket = (origin + delta) / NANOS[unit];
    counts.set(bucket, (counts.get(bucket) ?? 0) + 1);
  }
  return [...counts.entries()]
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([bucket, count]) => ({ bucket_start: arrowTimestamp(bucket, unit), count }));
}

/** The rows `SELECT * ... WHERE ts >= start AND ts < end` returns, in any order. */
function serverRows(values: bigint[], unit: Unit, bounds: Bounds, field: string, zoned: boolean) {
  const { start, end } = histogramGeometry(bounds);
  return values
    .filter((value) => {
      const source = value * NANOS[unit];
      return source >= BigInt(start) * MILLI && source < BigInt(end) * MILLI;
    })
    .map((value) => ({ [field]: arrowTimestamp(value, unit, zoned), message: 'm' }));
}

function randomCase(seed: number) {
  const random = prng(seed);
  // From 1962 to 2100: windows before the epoch exercise negative timestamps.
  const start = random.int(-240_000_000_000, 4_102_444_800_000);
  const length = random.pick([
    random.int(1, 47), // shorter than 48 ms: interval 1 ms, trailing bins empty
    random.int(48, 5_000),
    random.int(5_000, 3_600_000),
    random.pick([60_000, 900_000, 3_600_000, 86_400_000, 7 * 86_400_000]), // UI ranges
    random.int(3_600_000, 400 * 86_400_000),
  ]);
  const bounds = {
    startTime: new Date(start).toISOString(),
    endTime: new Date(start + length).toISOString(),
  };
  const { interval } = histogramGeometry(bounds);
  const unit = random.pick<Unit>(['ms', 'us', 'ns']);
  const scale = NANOS[unit];
  const lo = BigInt(start) * MILLI,
    hi = BigInt(start + length) * MILLI;
  const values: bigint[] = [];
  const count = random.int(0, 300);
  for (let i = 0; i < count; i++) {
    let nanos: bigint;
    switch (random.int(0, 5)) {
      case 0: // a bucket edge, or one unit either side of it
        nanos =
          lo +
          BigInt(random.int(0, HISTOGRAM_BUCKETS)) * BigInt(interval) * MILLI +
          BigInt(random.int(-1, 1)) * scale;
        break;
      case 1: // the window edges, or one unit either side of them
        nanos = random.pick([lo, hi]) + BigInt(random.int(-1, 1)) * scale;
        break;
      case 2: // outside the window
        nanos = random.pick([
          lo - 1n - BigInt(random.int(0, 1e9)),
          hi + BigInt(random.int(0, 1e9)),
        ]);
        break;
      default: // anywhere in the window, at nanosecond resolution
        nanos = lo + BigInt(Math.floor(random.next() * Number(hi - lo)));
    }
    values.push(nanos / scale);
  }
  return { bounds, unit, values, zoned: random.next() < 0.2 };
}

describe('histogramFromRows equals the server histogram', () => {
  it('for random windows, units and timestamps (property)', () => {
    for (let seed = 1; seed <= 3000; seed++) {
      const { bounds, unit, values, zoned } = randomCase(seed);
      const expected = histogramBuckets(serverHistogramRows(values, unit, bounds), bounds);
      const rows = serverRows(values, unit, bounds, 'p_timestamp', zoned);
      const derived = histogramFromRows(rows, 'p_timestamp', bounds);
      expect(derived, `seed ${seed}`).toEqual(expected);
      // Row order does not matter.
      expect(histogramFromRows([...rows].reverse(), 'p_timestamp', bounds), `seed ${seed}`).toEqual(
        expected,
      );
    }
  });
  it('for rows on the window and bucket edges', () => {
    // 1 hour / 48 = 75 s per bucket.
    const bounds = { startTime: '2026-10-06T00:00:00.000Z', endTime: '2026-10-06T01:00:00.000Z' };
    const at = (ms: number, extra = '') =>
      `${new Date(Date.parse(bounds.startTime) + ms).toISOString().slice(0, 23)}${extra}`;
    const rows = [
      at(0), // start is inclusive: bucket 0
      at(75_000 - 1, '999999'), // one nanosecond before the edge of bucket 1
      at(75_000), // exactly on the edge: bucket 1
      at(47 * 75_000), // first instant of the last bucket
      at(3_600_000 - 1, '999999'), // one nanosecond before the exclusive end
    ].map((p_timestamp) => ({ p_timestamp }));
    const values = [
      0n,
      75_000_000_000n - 1n,
      75_000_000_000n,
      47n * 75_000_000_000n,
      3_600_000_000_000n - 1n,
    ].map((offset) => BigInt(Date.parse(bounds.startTime)) * MILLI + offset);
    const derived = histogramFromRows(rows, 'p_timestamp', bounds)!;
    expect(derived).toEqual(histogramBuckets(serverHistogramRows(values, 'ns', bounds), bounds));
    expect(derived.bins.slice(0, 2)).toEqual([2, 1]);
    expect(derived.bins[47]).toBe(2);
    expect(derived.total).toBe(5);
  });
  it('for a window that 48 does not divide', () => {
    // 1001 ms: interval ceil(1001 / 48) = 21 ms, so 47 * 21 = 987 starts the last bucket.
    const bounds = { startTime: '2026-10-06T00:00:00.000Z', endTime: '2026-10-06T00:00:01.001Z' };
    const rows = ['00:00:00.986', '00:00:00.987', '00:00:01.000'].map((time) => ({
      p_timestamp: `2026-10-06T${time}`,
    }));
    const derived = histogramFromRows(rows, 'p_timestamp', bounds)!;
    expect(derived.interval).toBe(21);
    expect(derived.bins[46]).toBe(1);
    expect(derived.bins[47]).toBe(2);
  });
  it('for a window shorter than 48 ms, leaving trailing bins empty', () => {
    const bounds = { startTime: '2026-10-06T00:00:00.000Z', endTime: '2026-10-06T00:00:00.010Z' };
    const derived = histogramFromRows(
      [{ p_timestamp: '2026-10-06T00:00:00.009' }],
      'p_timestamp',
      bounds,
    )!;
    expect(derived.interval).toBe(1);
    expect(derived.bins[9]).toBe(1);
    expect(derived.bins.slice(10)).toEqual(Array(38).fill(0));
  });
  it('for no rows', () => {
    const bounds = { startTime: '2026-10-06T00:00:00Z', endTime: '2026-10-06T01:00:00Z' };
    expect(histogramFromRows([], 'p_timestamp', bounds)).toEqual(histogramBuckets([], bounds));
  });
  it('for the time partition field, offsets and space-separated timestamps', () => {
    const bounds = { startTime: '2026-10-06T00:00:00Z', endTime: '2026-10-06T01:00:00Z' };
    const rows = [
      { p_timestamp: '2026-10-05T00:00:00', event_time: '2026-10-06T00:00:00' },
      { p_timestamp: '2026-10-05T00:00:00', event_time: '2026-10-06 00:01:15.000' },
      { p_timestamp: '2026-10-05T00:00:00', event_time: '2026-10-06T05:31:15+05:30' },
    ];
    expect(histogramFromRows(rows, 'event_time', bounds)!.bins.slice(0, 3)).toEqual([1, 2, 0]);
    // The ingestion time is outside the window, so binning it would be wrong.
    expect(histogramFromRows(rows, 'p_timestamp', bounds)).toBeUndefined();
  });
  it('matches the demo evaluator for both queries', () => {
    const empty: LogFilterExpression = { combinator: 'and', groups: [] };
    const random = prng(7);
    for (let round = 0; round < 50; round++) {
      const start = Date.parse('2026-10-06T00:00:00Z') + random.int(0, 1e9);
      const bounds = {
        startTime: new Date(start).toISOString(),
        endTime: new Date(start + random.int(1, 7 * 86_400_000)).toISOString(),
      };
      const span = Date.parse(bounds.endTime) - start;
      const records = Array.from({ length: random.int(0, 120) }, () => ({
        p_timestamp: new Date(start + random.int(-span, 2 * span)).toISOString(),
        message: random.pick(['needle', 'hay']),
      }));
      const query = (sql: string): QueryRequest => ({ sql, ...bounds });
      const rows = executeDemoQuery(
        query(buildExplorerQuery('application_logs', 'needle', empty, 1000, 'p_timestamp', bounds)),
        records,
      );
      const histogram = histogramBuckets(
        executeDemoQuery(
          query(buildHistogramQuery('application_logs', 'needle', empty, bounds)),
          records,
        ),
        bounds,
      );
      expect(histogramFromRows(rows, 'p_timestamp', bounds), `round ${round}`).toEqual(histogram);
    }
  });
});

describe('histogramFromRows declines rows it cannot bin exactly', () => {
  const bounds = { startTime: '2026-10-06T00:00:00Z', endTime: '2026-10-06T01:00:00Z' };
  it.each([
    ['the exclusive end', '2026-10-06T01:00:00'],
    ['before the start', '2026-10-05T23:59:59.999999999'],
    ['a missing value', undefined],
    ['a null', null],
    ['a number', 1_791_244_800_000],
    ['a non-ISO string', 'Oct 6 2026 00:10:00'],
    ['a date only', '2026-10-06'],
    ['an offset without a colon', '2026-10-06T00:10:00+0000'],
    ['an expanded year', '+002026-10-06T00:10:00'],
    ['more than 9 fraction digits', '2026-10-06T00:10:00.1234567890'],
  ])('%s', (_, value) => {
    expect(
      histogramFromRows(
        [{ p_timestamp: '2026-10-06T00:10:00' }, { p_timestamp: value }],
        'p_timestamp',
        bounds,
      ),
    ).toBeUndefined();
  });
});

it('reads server timestamps down to the millisecond in every browser', () => {
  expect(serverTimestampMillis('2026-10-06T00:00:00.999999999')).toBe(
    Date.parse('2026-10-06T00:00:00.999Z'),
  );
  expect(serverTimestampMillis('1969-12-31T23:59:59.9999')).toBe(-1);
  expect(serverTimestampMillis('2026-10-06T00:00:00.5')).toBe(
    Date.parse('2026-10-06T00:00:00.500Z'),
  );
  expect(serverTimestampMillis('2026-10-06T00:00:00-01:30')).toBe(
    Date.parse('2026-10-06T01:30:00Z'),
  );
});

// ---- Scheduling -----------------------------------------------------------
const bounds = { startTime: '2026-10-06T00:00:00.000Z', endTime: '2026-10-06T01:00:00.000Z' };
const criteria = compileLogCriteria('app', 'needle', { combinator: 'and', groups: [] });
const row = (minute: number) => ({
  p_timestamp: new Date(Date.parse(bounds.startTime) + minute * 60_000).toISOString().slice(0, 23),
});

function fakeClient() {
  const calls: { request: QueryRequest; signal?: AbortSignal; settle: (value: unknown) => void }[] =
    [];
  return {
    calls,
    client: {
      query: (request: QueryRequest, signal?: AbortSignal) =>
        new Promise<LogRecord[]>((resolve, reject) => {
          signal?.addEventListener('abort', () =>
            reject(new DOMException('Aborted', 'AbortError')),
          );
          calls.push({
            request,
            signal,
            settle: (value) =>
              value instanceof Error ? reject(value) : resolve(value as LogRecord[]),
          });
        }),
    },
  };
}
const serverBins = [{ bucket_start: '2026-10-06T00:00:00', count: 731 }];
const live = () => new AbortController().signal;
const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

function request(
  client: HistogramRequest['client'],
  overrides: Partial<HistogramRequest> = {},
): HistogramRequest {
  return {
    client,
    criteria,
    bounds,
    timestampField: 'p_timestamp',
    limit: 100,
    show: true,
    rows: { loading: false, data: [row(1), row(2)] },
    ...overrides,
  };
}

describe('loadHistogram', () => {
  it('derives the histogram without a query when the rows hold every match', async () => {
    const { client, calls } = fakeClient();
    const result = await loadHistogram({}, request(client), live());
    expect(calls).toHaveLength(0);
    expect(result?.total).toBe(2);
  });
  it('queries the server once the rows reach the limit', async () => {
    const { client, calls } = fakeClient();
    const rows = Array.from({ length: 100 }, (_, i) => row(i % 60));
    const pending = loadHistogram(
      {},
      request(client, { rows: { loading: false, data: rows } }),
      live(),
    );
    expect(calls).toHaveLength(1);
    expect(calls[0].request).toMatchObject(bounds);
    expect(calls[0].request.sql).toContain('DATE_BIN');
    expect(calls[0].request.sql).not.toContain('LIMIT');
    calls[0].settle(serverBins);
    expect((await pending)?.total).toBe(731);
  });
  it('sends whole-minute body bounds while the SQL keeps the exact range', async () => {
    const { client, calls } = fakeClient();
    const exact = { startTime: '2026-10-06T00:00:30.500Z', endTime: '2026-10-06T00:59:10.250Z' };
    const rows = Array.from({ length: 100 }, (_, i) => row(i % 59));
    void loadHistogram(
      {},
      request(client, { bounds: exact, rows: { loading: false, data: rows } }),
      live(),
    );
    expect(calls).toHaveLength(1);
    expect(calls[0].request).toMatchObject({
      startTime: '2026-10-06T00:00:00.000Z',
      endTime: '2026-10-06T01:00:00.000Z',
    });
    expect(calls[0].request.sql).toContain('2026-10-06T00:59:10.250Z');
  });
  it('waits for the rows, then runs at most one query', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const waiting = new AbortController();
    const first = loadHistogram(
      store,
      request(client, { rows: { loading: true } }),
      waiting.signal,
    );
    await flush();
    expect(calls).toHaveLength(0);
    waiting.abort();
    await expect(first).rejects.toThrow();
    const full = Array.from({ length: 100 }, () => row(5));
    const second = loadHistogram(
      store,
      request(client, { rows: { loading: false, data: full } }),
      live(),
    );
    expect(calls).toHaveLength(1);
    calls[0].settle(serverBins);
    expect((await second)?.total).toBe(731);
  });
  it('never queries for a hidden histogram, and queries when it is shown again', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    expect(await loadHistogram(store, request(client, { show: false, rows: full }), live())).toBe(
      undefined,
    );
    expect(
      await loadHistogram(store, request(client, { show: false, rows: { loading: true } }), live()),
    ).toBe(undefined);
    expect(calls).toHaveLength(0);
    // A hidden histogram still gets the free derived total.
    expect((await loadHistogram({}, request(client, { show: false }), live()))?.total).toBe(2);
    const shown = loadHistogram(store, request(client, { rows: full }), live());
    expect(calls).toHaveLength(1);
    calls[0].settle(serverBins);
    expect((await shown)?.total).toBe(731);
  });
  it('reuses the result or the request in flight for the same criteria and bounds', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const first = loadHistogram(store, request(client, { rows: full }), live());
    // The limit changes while the query runs: the records reload, the histogram does not.
    const second = loadHistogram(
      store,
      request(client, { limit: 1000, rows: { loading: true } }),
      live(),
    );
    const hidden = loadHistogram(store, request(client, { show: false, rows: full }), live());
    calls[0].settle(serverBins);
    expect((await first)?.total).toBe(731);
    expect((await second)?.total).toBe(731);
    expect((await hidden)?.total).toBe(731);
    expect((await loadHistogram(store, request(client, { rows: full }), live()))?.total).toBe(731);
    expect(calls).toHaveLength(1);
    expect(calls[0].signal?.aborted).toBe(false);
  });
  it('cancels the query of superseded criteria or bounds and never returns it', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const stale = new AbortController();
    const old = loadHistogram(store, request(client, { rows: full }), stale.signal);
    stale.abort(); // the page's loader changed
    const other = compileLogCriteria('app', 'other', { combinator: 'and', groups: [] });
    const next = loadHistogram(
      store,
      request(client, { criteria: other, rows: { loading: true } }),
      live(),
    );
    expect(calls[0].signal?.aborted).toBe(true);
    await expect(old).rejects.toThrow();
    calls[0].settle(serverBins);
    await flush();
    expect(store.entry).toBeUndefined();
    // The new search waits for its own rows.
    expect(calls).toHaveLength(1);
    void next.catch(() => {});
  });
  it('starts with the records when the same criteria filled the limit last time', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const first = loadHistogram(store, request(client, { rows: full }), live());
    calls[0].settle(serverBins);
    await first;
    // Refresh: new bounds, records still loading. The histogram starts now.
    const refreshed = { ...bounds };
    const second = loadHistogram(
      store,
      request(client, { bounds: refreshed, rows: { loading: true } }),
      live(),
    );
    expect(calls).toHaveLength(2);
    expect(calls[1].request.sql).toContain('DATE_BIN');
    // The records arrive full: the same request answers, no third query.
    const third = loadHistogram(store, request(client, { bounds: refreshed, rows: full }), live());
    calls[1].settle(serverBins);
    expect((await second)?.total).toBe(731);
    expect((await third)?.total).toBe(731);
    expect(calls).toHaveLength(2);
  });
  it('drops an early histogram query when the records hold every match after all', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const first = loadHistogram(store, request(client, { rows: full }), live());
    calls[0].settle(serverBins);
    await first;
    const narrower = { ...bounds };
    const early = new AbortController();
    void loadHistogram(
      store,
      request(client, { bounds: narrower, rows: { loading: true } }),
      early.signal,
    ).catch(() => {});
    expect(calls).toHaveLength(2);
    early.abort();
    const derived = await loadHistogram(store, request(client, { bounds: narrower }), live());
    expect(derived?.total).toBe(2);
    expect(calls[1].signal?.aborted).toBe(true);
    // Now known to be rare: the next refresh waits for its records.
    void loadHistogram(
      store,
      request(client, { bounds: { ...bounds }, rows: { loading: true } }),
      live(),
    ).catch(() => {});
    expect(calls).toHaveLength(2);
  });
  it('does not start early for a larger limit or a hidden histogram', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const first = loadHistogram(store, request(client, { rows: full }), live());
    calls[0].settle(serverBins);
    await first;
    const loading = { loading: true };
    void loadHistogram(
      store,
      request(client, { bounds: { ...bounds }, limit: 1000, rows: loading }),
      live(),
    ).catch(() => {});
    void loadHistogram(
      store,
      request(client, { bounds: { ...bounds }, show: false, rows: loading }),
      live(),
    ).catch(() => {});
    expect(calls).toHaveLength(1);
  });
  it('cancels the query when the page leaves', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const full = { loading: false, data: Array.from({ length: 100 }, () => row(5)) };
    const pending = loadHistogram(store, request(client, { rows: full }), live());
    releaseHistogram(store);
    expect(calls[0].signal?.aborted).toBe(true);
    await expect(pending).rejects.toThrow();
  });
  it('falls back to the query when the records fail, and retries a failed query', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const failed = loadHistogram(
      store,
      request(client, { rows: { loading: false, error: new Error('records failed') } }),
      live(),
    );
    expect(calls).toHaveLength(1);
    calls[0].settle(new Error('Histogram unavailable'));
    await expect(failed).rejects.toThrow('Histogram unavailable');
    const retry = loadHistogram(
      store,
      request(client, { rows: { loading: false, error: new Error('records failed') } }),
      live(),
    );
    expect(calls).toHaveLength(2);
    calls[1].settle(serverBins);
    expect((await retry)?.total).toBe(731);
  });
  it('queries when the rows cannot be binned or the field is not the query field', async () => {
    const { client, calls } = fakeClient();
    void loadHistogram(
      {},
      request(client, { rows: { loading: false, data: [{ p_timestamp: 'garbage' }] } }),
      live(),
    );
    void loadHistogram({}, request(client, { timestampField: 'event_time' }), live());
    expect(calls).toHaveLength(2);
  });
  it('does nothing until the page is ready', async () => {
    const { client, calls } = fakeClient();
    expect(await loadHistogram({}, undefined, live())).toBeUndefined();
    expect(calls).toHaveLength(0);
  });
});
