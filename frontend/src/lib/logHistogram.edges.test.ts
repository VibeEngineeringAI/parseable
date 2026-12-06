import { describe, expect, it } from 'vitest';
import {
  histogramFromRows,
  loadHistogram,
  serverTimestampMillis,
  type HistogramRequest,
  type HistogramStore,
} from './logHistogram';
import { compileLogCriteria, histogramBuckets, histogramGeometry, type Bounds } from './logQuery';
import { timeBounds } from './query';
import type { LogRecord, QueryRequest } from './types';

// Tester's adversarial cases for fts2/ui-histogram-from-rows.
const bounds = { startTime: '2026-10-06T00:00:00.000Z', endTime: '2026-10-06T01:00:00.000Z' };
const criteria = compileLogCriteria('app', 'needle', { combinator: 'and', groups: [] });
const at = (ms: number) => new Date(ms).toISOString().slice(0, 23);
const row = (minute: number) => ({
  p_timestamp: at(Date.parse(bounds.startTime) + minute * 60_000),
});
const live = () => new AbortController().signal;

function fakeClient() {
  const calls: { request: QueryRequest; settle: (value: unknown) => void }[] = [];
  return {
    calls,
    client: {
      query: (request: QueryRequest, signal?: AbortSignal) =>
        new Promise<LogRecord[]>((resolve, reject) => {
          signal?.addEventListener('abort', () =>
            reject(new DOMException('Aborted', 'AbortError')),
          );
          calls.push({ request, settle: (value) => resolve(value as LogRecord[]) });
        }),
    },
  };
}
const request = (
  client: HistogramRequest['client'],
  overrides: Partial<HistogramRequest> = {},
): HistogramRequest => ({
  client,
  criteria,
  bounds,
  timestampField: 'p_timestamp',
  limit: 100,
  show: true,
  rows: { loading: false, data: [row(1), row(2)] },
  ...overrides,
});

describe('bucketing is timezone independent (run under any TZ)', () => {
  // Local-time ranges across DST transitions resolve to UTC instants first, so the
  // bins are pure epoch arithmetic. Compare against the server-shaped answer the
  // DATE_BIN query returns for the same rows (naive UTC bucket starts).
  const ranges: Bounds[] = [
    // US fall back: 25 local hours
    { startTime: '2026-11-01T00:00:00-04:00', endTime: '2026-11-02T00:00:00-05:00' },
    // US spring forward: 23 local hours
    { startTime: '2026-03-08T00:00:00-05:00', endTime: '2026-03-09T00:00:00-04:00' },
    // Lord Howe half-hour DST, Kathmandu +05:45
    { startTime: '2026-04-05T01:00:00+11:00', endTime: '2026-04-05T03:00:00+10:30' },
    { startTime: '2026-12-05T00:00:00+05:45', endTime: '2026-12-05T00:00:00.047+05:45' },
  ];
  for (const range of ranges) {
    it(`${range.startTime} .. ${range.endTime}`, () => {
      const { start, end, interval } = histogramGeometry(range);
      const ts: number[] = [];
      for (let k = 0; k < 48; k++) {
        const edge = start + k * interval;
        for (const t of [edge - 1, edge, edge + 1, edge + interval - 1])
          if (t >= start && t < end) ts.push(t);
      }
      const rows = ts.map((t) => ({ p_timestamp: at(t) }));
      const counts = new Map<number, number>();
      for (const t of ts) {
        const bucket = start + Math.floor((t - start) / interval) * interval;
        counts.set(bucket, (counts.get(bucket) ?? 0) + 1);
      }
      const server = histogramBuckets(
        [...counts].map(([bucket, count]) => ({ bucket_start: at(bucket), count })),
        range,
      );
      expect(histogramFromRows(rows, 'p_timestamp', range)).toEqual(server);
      expect(timeBounds(range).startTime).toBe(new Date(start).toISOString());
    });
  }
});

describe('server timestamp shapes', () => {
  it('reads every shape the server prints for a Timestamp(ms) column', () => {
    // Arrow JSON for naive Timestamp(Millisecond): no fraction when it is zero.
    expect(serverTimestampMillis('2026-12-06T03:30:20')).toBe(Date.parse('2026-12-06T03:30:20Z'));
    expect(serverTimestampMillis('2026-12-06T03:30:20.1')).toBe(
      Date.parse('2026-12-06T03:30:20.100Z'),
    );
    expect(serverTimestampMillis('2026-12-06T03:30:20.127')).toBe(
      Date.parse('2026-12-06T03:30:20.127Z'),
    );
  });
  it('declines epoch numbers and numeric strings, so the server histogram is used', () => {
    for (const value of [1_765_000_000_000, '1765000000000', '2026-12-06T03:30:20.127 UTC', '']) {
      expect(serverTimestampMillis(value)).toBeNaN();
      expect(
        histogramFromRows([{ p_timestamp: value as never }], 'p_timestamp', {
          startTime: '2025-01-01T00:00:00Z',
          endTime: '2027-01-01T00:00:00Z',
        }),
      ).toBeUndefined();
    }
  });
});

describe('loadHistogram keeps the total consistent with the rows shown', () => {
  // NIT: a stored histogram for the same criteria and bounds wins over fresh
  // complete rows. Rows can grow for the same bounds (late ingest, a staging
  // flush, a time-partitioned stream backfilled with past event times), so after
  // a limit change the page can say "3 records loaded of 2 matching".
  it('prefers a fresh derived histogram over a stored one', async () => {
    const { client, calls } = fakeClient();
    const store: HistogramStore = {};
    const first = await loadHistogram(store, request(client), live());
    expect(first?.total).toBe(2);
    const later = { loading: false, data: [row(1), row(2), row(3)] };
    const second = await loadHistogram(
      store,
      request(client, { limit: 1000, rows: later }),
      live(),
    );
    expect(calls).toHaveLength(0);
    expect(second?.total).toBeGreaterThanOrEqual(later.data.length);
  });
});
