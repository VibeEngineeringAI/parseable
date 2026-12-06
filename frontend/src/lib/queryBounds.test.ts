import { describe, expect, it } from 'vitest';
import { apmTransportBounds } from './apm';
import { buildHistogramFromCriteria, buildRowsFromCriteria, compileLogCriteria } from './logQuery';
import { timeBounds } from './query';
import { wholeMinuteBounds } from './queryBounds';

const range = (startTime: string, endTime: string) => ({ startTime, endTime });

describe('wholeMinuteBounds', () => {
  it('floors the start and ceils the end to whole UTC minutes', () => {
    expect(
      wholeMinuteBounds(range('2026-12-06T03:31:00.500Z', '2026-12-06T03:32:59.999Z')),
    ).toEqual(range('2026-12-06T03:31:00.000Z', '2026-12-06T03:33:00.000Z'));
    // A window inside one minute covers that whole minute.
    expect(
      wholeMinuteBounds(range('2026-12-06T03:31:30.000Z', '2026-12-06T03:31:40.000Z')),
    ).toEqual(range('2026-12-06T03:31:00.000Z', '2026-12-06T03:32:00.000Z'));
    // One millisecond past a boundary moves to the next minute.
    expect(
      wholeMinuteBounds(range('2026-12-06T03:31:00.000Z', '2026-12-06T03:33:00.001Z')).endTime,
    ).toBe('2026-12-06T03:34:00.000Z');
  });

  it('keeps bounds already on a whole minute unchanged', () => {
    const exact = range('2026-12-06T03:31:00.000Z', '2026-12-06T03:33:00.000Z');
    expect(wholeMinuteBounds(exact)).toEqual(exact);
    expect(wholeMinuteBounds(range('2026-12-06T03:31:00Z', '2026-12-06T04:00:00Z'))).toEqual(
      range('2026-12-06T03:31:00.000Z', '2026-12-06T04:00:00.000Z'),
    );
    // Idempotent.
    const once = wholeMinuteBounds(range('2026-12-06T03:31:07.250Z', '2026-12-06T03:32:59.999Z'));
    expect(wholeMinuteBounds(once)).toEqual(once);
  });

  it('rounds the instant, not the wall clock, for offsets and DST transitions', () => {
    // America/Chicago spring forward: 02:00 CST does not exist, 01:59:59 CST -> 03:00 CDT.
    expect(
      wholeMinuteBounds(range('2026-03-08T01:59:30-06:00', '2026-03-08T03:00:30-05:00')),
    ).toEqual(range('2026-03-08T07:59:00.000Z', '2026-03-08T08:01:00.000Z'));
    // Fall back: 01:30 happens twice; the offset picks the instant.
    expect(
      wholeMinuteBounds(range('2026-11-01T01:30:15-05:00', '2026-11-01T01:30:15-06:00')),
    ).toEqual(range('2026-11-01T06:30:00.000Z', '2026-11-01T07:31:00.000Z'));
    // Half- and quarter-hour offsets still put minute boundaries on UTC minutes.
    expect(
      wholeMinuteBounds(range('2026-12-06T09:01:10+05:30', '2026-12-06T09:16:50+05:45')),
    ).toEqual(range('2026-12-06T03:31:00.000Z', '2026-12-06T03:32:00.000Z'));
  });

  it('does not depend on the process time zone', () => {
    const input = range('2026-03-08T07:59:30.000Z', '2026-03-08T08:00:30.000Z');
    const expected = range('2026-03-08T07:59:00.000Z', '2026-03-08T08:01:00.000Z');
    const original = process.env.TZ;
    try {
      for (const tz of ['UTC', 'America/Chicago', 'Asia/Kolkata', 'Asia/Kathmandu']) {
        process.env.TZ = tz;
        expect(wholeMinuteBounds(input)).toEqual(expected);
      }
    } finally {
      process.env.TZ = original;
    }
  });

  it('handles times before the epoch and leaves invalid ranges unchanged', () => {
    expect(
      wholeMinuteBounds(range('1969-12-31T23:59:30.500Z', '1969-12-31T23:59:59.999Z')),
    ).toEqual(range('1969-12-31T23:59:00.000Z', '1970-01-01T00:00:00.000Z'));
    // Never throws during render; the SQL builder's timeBounds rejects these.
    for (const invalid of [
      range('2026-12-06T03:33:00Z', '2026-12-06T03:31:00Z'),
      range('2026-12-06T03:31:30Z', '2026-12-06T03:31:30Z'),
      range('not a date', '2026-12-06T03:31:00Z'),
      range('2026-12-06T03:31:00Z', ''),
    ])
      expect(wholeMinuteBounds(invalid)).toBe(invalid);
  });

  it('always covers the exact range it widens', () => {
    // Deterministic LCG so a failure reproduces.
    let seed = 0x2026_1205;
    const next = (max: number) => {
      seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
      return seed % max;
    };
    for (let i = 0; i < 500; i++) {
      const start = Date.UTC(2026, 2, 8) + next(3 * 86_400_000);
      const end = start + 1 + next(7_200_000);
      const exact = range(new Date(start).toISOString(), new Date(end).toISOString());
      const wide = wholeMinuteBounds(exact);
      const ws = Date.parse(wide.startTime),
        we = Date.parse(wide.endTime);
      expect(ws % 60_000).toBe(0);
      expect(we % 60_000).toBe(0);
      expect(ws <= start && start - ws < 60_000).toBe(true);
      expect(we >= end && we - end < 60_000).toBe(true);
    }
  });

  it('is never wider than the transport bounds APM, agents and errors already send', () => {
    for (const bounds of [
      range('2026-12-06T03:31:00.500Z', '2026-12-06T03:32:59.999Z'),
      range('2026-12-06T03:31:00.000Z', '2026-12-06T03:33:00.000Z'),
    ]) {
      const ours = wholeMinuteBounds(bounds),
        apm = apmTransportBounds(bounds);
      expect(Date.parse(apm.startTime)).toBeLessThanOrEqual(Date.parse(ours.startTime));
      expect(Date.parse(apm.endTime)).toBeGreaterThanOrEqual(Date.parse(ours.endTime));
    }
  });
});

describe('Logs page queries filter the exact range in SQL', () => {
  // LogsPage sends these SQL strings with wholeMinuteBounds(bounds) as the body,
  // so the SQL itself must carry the exact, unrounded bounds.
  const bounds = timeBounds(range('2026-12-06T03:31:30.250Z', '2026-12-06T03:32:59.999Z'));
  const criteria = compileLogCriteria('events', 'timeout', { combinator: 'and', groups: [] });
  const exactWhere = `"p_timestamp" >= TIMESTAMP '2026-12-06T03:31:30.250Z' AND "p_timestamp" < TIMESTAMP '2026-12-06T03:32:59.999Z'`;

  it('rows query', () => {
    expect(buildRowsFromCriteria(criteria, 100, bounds)).toContain(exactWhere);
  });

  it('histogram query', () => {
    const sql = buildHistogramFromCriteria(criteria, bounds);
    expect(sql).toContain(exactWhere);
    expect(sql).toContain(`TIMESTAMP '2026-12-06T03:31:30.250Z') AS "bucket_start"`);
  });

  it('the body differs from the SQL bounds only by rounding to the minute', () => {
    expect(wholeMinuteBounds(bounds)).toEqual(
      range('2026-12-06T03:31:00.000Z', '2026-12-06T03:33:00.000Z'),
    );
  });
});
