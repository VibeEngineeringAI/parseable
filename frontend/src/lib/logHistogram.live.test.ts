import { describe, expect, it } from 'vitest';
import { histogramFromRows } from './logHistogram';
import {
  buildHistogramFromCriteria,
  buildRowsFromCriteria,
  compileLogCriteria,
  histogramBuckets,
  histogramGeometry,
  type Bounds,
  type LogFilterExpression,
} from './logQuery';

// Differential against a REAL server: the derived histogram must equal the
// DATE_BIN query, and "fewer rows than LIMIT" must mean COUNT(*) rows.
// Opt-in: PARSEABLE_LIVE_URL=http://127.0.0.1:18740 PARSEABLE_LIVE_STREAMS=ps:p_timestamp,tp:event_time
// PARSEABLE_LIVE_WIDE_BODY=tp (streams whose request body needs a wide range,
// e.g. time-partitioned data ingested later than its event time).
const base = process.env.PARSEABLE_LIVE_URL;
const auth =
  'Basic ' + Buffer.from(process.env.PARSEABLE_LIVE_AUTH ?? 'admin:admin').toString('base64');
const streams = (process.env.PARSEABLE_LIVE_STREAMS ?? 'ps:p_timestamp')
  .split(',')
  .map((s) => s.split(':') as [string, string]);
const wideBody = new Set((process.env.PARSEABLE_LIVE_WIDE_BODY ?? '').split(','));
const empty: LogFilterExpression = { combinator: 'and', groups: [] };
const MINUTE = 60_000;

async function query(sql: string, body: Bounds) {
  const response = await fetch(`${base}/api/v1/query`, {
    method: 'POST',
    headers: { Authorization: auth, 'Content-Type': 'application/json' },
    body: JSON.stringify({ query: sql, ...body, sendNull: true }),
  });
  if (!response.ok) throw new Error(`${response.status} ${await response.text()}`);
  return (await response.json()) as Record<string, unknown>[];
}

function prng(seed: number) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const iso = (ms: number) => new Date(ms).toISOString();

describe.skipIf(!base)('live server', () => {
  for (const [stream, field] of streams) {
    it(
      `${stream}.${field}: derived histogram == DATE_BIN, rows < LIMIT == COUNT(*)`,
      { timeout: 900_000 },
      async () => {
        const ts = `"${field}"`;
        const everything = {
          startTime: '2000-01-01T00:00:00.000Z',
          endTime: '2100-01-01T00:00:00.000Z',
        };
        const [range] = await query(
          `SELECT CAST(MIN(${ts}) AS VARCHAR) AS lo, CAST(MAX(${ts}) AS VARCHAR) AS hi FROM "${stream}"`,
          everything,
        );
        const distinct = (
          await query(
            `SELECT DISTINCT CAST(${ts} AS VARCHAR) AS t FROM "${stream}" ORDER BY t LIMIT 200000`,
            everything,
          )
        ).map((r) => Date.parse(String(r.t).replace(' ', 'T') + 'Z'));
        const lo = Date.parse(String(range.lo).replace(' ', 'T') + 'Z');
        const hi = Date.parse(String(range.hi).replace(' ', 'T') + 'Z') + 1;
        const rnd = prng(20261205);
        const pick = <T>(xs: readonly T[]) => xs[Math.floor(rnd() * xs.length)];
        const stats = {
          windows: 0,
          derived: 0,
          full: 0,
          declined: 0,
          bucketEdgeRows: 0,
          startRows: 0,
          endOnRow: 0,
          dst: 0,
        };
        const failures: string[] = [];
        const dstWindows: [number, number][] = [
          [Date.parse('2026-03-08T05:00:00Z'), Date.parse('2026-03-08T09:00:00Z')],
          [Date.parse('2026-03-08T06:59:59.001Z'), Date.parse('2026-03-08T07:00:00.999Z')],
          [Date.parse('2026-03-29T00:00:00Z'), Date.parse('2026-03-29T02:00:00Z')],
          [Date.parse('2026-10-25T00:30:00Z'), Date.parse('2026-10-25T01:30:00.017Z')],
          [Date.parse('2026-11-01T04:00:00Z'), Date.parse('2026-11-01T08:00:00Z')],
          [Date.parse('2026-11-01T05:00:00.5Z'), Date.parse('2026-11-01T07:00:00.25Z')],
          [Date.parse('2026-10-25T00:00:00Z'), Date.parse('2026-11-01T08:00:00Z')], // 7 days across both
          [Date.parse('2026-03-01T00:00:00Z'), Date.parse('2026-12-06T00:00:00Z')], // ~9 months, 3 DSTs
        ];
        const terms = ['', 'alpha', 'beta', 'needle', '50%', 'off_path', 'zz_absent', 'a'];
        for (let i = 0; i < 140; i++) {
          let start: number, end: number;
          const kind = i % 7;
          if (kind === 0 && field !== 'p_timestamp') {
            [start, end] = pick(dstWindows);
            stats.dst++;
          } else if (kind === 1) {
            // start exactly on a row, interval chosen so rows land on bucket edges
            start = pick(distinct);
            const next = distinct.find((t) => t > start) ?? start + 1;
            end = start + 48 * (next - start);
          } else if (kind === 2) {
            // end exactly on a row (end-exclusive)
            end = pick(distinct);
            start = end - 1 - Math.floor(rnd() * 20 * MINUTE);
            stats.endOnRow++;
          } else if (kind === 3) {
            // UI presets ending at a random instant
            end = lo + Math.floor(rnd() * (hi - lo + 2 * MINUTE));
            start = end - pick([5, 15, 30, 60, 180, 360, 1440]) * MINUTE;
          } else if (kind === 4) {
            // a window shorter than 48 ms, and a few odd ones
            start = pick(distinct) - Math.floor(rnd() * 10);
            end = start + 1 + Math.floor(rnd() * 60);
          } else {
            start = lo + Math.floor(rnd() * (hi - lo));
            end = start + 1 + Math.floor(rnd() * Math.min(hi - start + MINUTE, 3 * 3600_000));
          }
          const bounds = { startTime: iso(start), endTime: iso(end) };
          // The UI sends the SQL bounds as the body bounds; do the same unless told otherwise.
          const body = wideBody.has(stream) ? everything : bounds;
          const term = kind === 1 ? pick(['beta', 'needle']) : pick(terms);
          const criteria = compileLogCriteria(stream, term, empty, field);
          const [{ c: count }] = await query(
            `SELECT COUNT(*) AS c FROM ${criteria.source} WHERE ${criteria.predicate ? criteria.predicate + ' AND ' : ''}${ts} >= TIMESTAMP '${bounds.startTime}' AND ${ts} < TIMESTAMP '${bounds.endTime}'`,
            body,
          );
          for (const limit of [100, 1000, 10000, Number(count) + 1, Math.max(1, Number(count))]) {
            if (limit < 1 || limit > 10000) continue;
            stats.windows++;
            const rows = await query(buildRowsFromCriteria(criteria, limit, bounds), body);
            const label = `${stream} ${JSON.stringify(bounds)} term=${JSON.stringify(term)} limit=${limit}`;
            if (rows.length >= limit) {
              stats.full++;
              continue;
            }
            if (rows.length !== Number(count))
              failures.push(`${label}: rows ${rows.length} < LIMIT but COUNT(*) = ${count}`);
            const derived = histogramFromRows(rows, field, bounds);
            if (!derived) {
              stats.declined++;
              failures.push(`${label}: declined ${JSON.stringify(rows[0]?.[field])}`);
              continue;
            }
            stats.derived++;
            const server = histogramBuckets(
              await query(buildHistogramFromCriteria(criteria, bounds), body),
              bounds,
            );
            if (JSON.stringify(derived) !== JSON.stringify(server))
              failures.push(
                `${label}: derived ${JSON.stringify(derived.bins)} != server ${JSON.stringify(server.bins)}`,
              );
            const { interval } = histogramGeometry(bounds);
            for (const row of rows) {
              const t = Date.parse(String(row[field]) + 'Z');
              if (t === start) stats.startRows++;
              else if ((t - start) % interval === 0) stats.bucketEdgeRows++;
            }
          }
        }
        console.log(stream, JSON.stringify(stats));
        expect(failures.slice(0, 20)).toEqual([]);
        expect(stats.derived).toBeGreaterThan(20);
      },
    );
  }
});
