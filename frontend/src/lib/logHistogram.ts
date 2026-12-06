import {
  HISTOGRAM_BUCKETS,
  buildHistogramFromCriteria,
  histogramBuckets,
  histogramGeometry,
  type Bounds,
  type HistogramAggregate,
  type LogCriteria,
} from './logQuery';
import { quoteIdentifier } from './query';
import { wholeMinuteBounds } from './queryBounds';
import type { LogRecord, ParseableClient } from './types';

// ISO 8601 as the server prints Arrow timestamps: naive UTC, or with a Z or
// ±HH:MM offset. Any other shape is left to the server.
const SERVER_TIMESTAMP =
  /^(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?(Z|[+-]\d{2}:\d{2})?$/;

/**
 * Epoch milliseconds of a timestamp the server returned, rounded down, or NaN.
 * Digits past the millisecond are dropped here rather than by `Date.parse`,
 * whose handling of them is not specified, so every browser floors the same way.
 */
export function serverTimestampMillis(value: unknown): number {
  if (typeof value !== 'string') return NaN;
  const match = SERVER_TIMESTAMP.exec(value);
  if (!match) return NaN;
  const [, date, time, fraction = '', zone = 'Z'] = match;
  return Date.parse(`${date}T${time}.${fraction.padEnd(3, '0').slice(0, 3)}${zone}`);
}

/**
 * The histogram the server's DATE_BIN query returns, computed from the rows
 * themselves. Valid only when `rows` are every row matching the criteria in
 * `bounds`, that is when the records query returned fewer rows than its LIMIT.
 *
 * The server keeps `start <= ts < end` and bins with
 * `DATE_BIN(interval, ts, start)`, i.e. `start + floor((ts - start) / interval) * interval`.
 * The bounds and interval are whole milliseconds, so flooring `ts` to the
 * millisecond first changes neither the window test nor the bin.
 *
 * Returns undefined when a row's timestamp cannot be read or lies outside the
 * window: the rows are then not what this function assumes, and the caller
 * asks the server instead.
 */
export function histogramFromRows(
  rows: readonly LogRecord[],
  timestampField: string,
  bounds: Bounds,
): HistogramAggregate | undefined {
  const { start, end, interval } = histogramGeometry(bounds);
  const bins = Array<number>(HISTOGRAM_BUCKETS).fill(0);
  for (const row of rows) {
    const timestamp = serverTimestampMillis(row[timestampField]);
    if (!(timestamp >= start && timestamp < end)) return undefined;
    bins[Math.floor((timestamp - start) / interval)] += 1;
  }
  return { bins, total: rows.length, start, end, interval };
}

export type HistogramRows = Readonly<{ data?: LogRecord[]; loading: boolean; error?: Error }>;
export type HistogramRequest = Readonly<{
  client: Pick<ParseableClient, 'query'>;
  criteria: LogCriteria;
  bounds: Bounds;
  timestampField: string;
  /** LIMIT of the records query whose state is `rows`. */
  limit: number;
  /** Whether the histogram is visible. A hidden histogram never queries the server. */
  show: boolean;
  /** The records query for the same criteria, bounds and limit. */
  rows: HistogramRows;
}>;
type Entry = {
  criteria: LogCriteria;
  bounds: Bounds;
  controller: AbortController;
  result: Promise<HistogramAggregate>;
  settled: boolean;
};
/**
 * The histogram of the latest criteria and bounds, finished or in flight,
 * keyed by object identity: the page memoizes criteria and captures new
 * bounds on every refresh, so an entry never outlives the search it was
 * computed for. `full` is set when the latest records answer filled its LIMIT.
 */
export type HistogramStore = { entry?: Entry; full?: { criteria: LogCriteria; limit: number } };

/** Cancels the stored server request, if any, and forgets the stored histogram. */
export function releaseHistogram(store: HistogramStore) {
  store.entry?.controller.abort();
  store.entry = undefined;
}

const sameCriteria = (a: LogCriteria, b: LogCriteria) =>
  a.source === b.source && a.predicate === b.predicate && a.timestamp === b.timestamp;

function untilAborted<T>(result: Promise<T>, signal: AbortSignal): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const aborted = () => reject(signal.reason ?? new DOMException('Aborted', 'AbortError'));
    if (signal.aborted) return aborted();
    signal.addEventListener('abort', aborted, { once: true });
    result.then(resolve, reject).finally(() => signal.removeEventListener('abort', aborted));
  });
}

function query(
  store: HistogramStore,
  client: HistogramRequest['client'],
  criteria: LogCriteria,
  bounds: Bounds,
): Entry {
  const controller = new AbortController();
  const result = client
    // The SQL filters the exact bounds; the body covers whole minutes so the
    // server's minute-aligned scan keeps the last partial minute.
    .query(
      { sql: buildHistogramFromCriteria(criteria, bounds), ...wholeMinuteBounds(bounds) },
      controller.signal,
    )
    .then((data) => histogramBuckets(data, bounds));
  const entry: Entry = { criteria, bounds, controller, result, settled: false };
  store.entry = entry;
  result.then(
    () => (entry.settled = true),
    // A failed request is not kept, so a retry queries again.
    () => {
      if (store.entry === entry) store.entry = undefined;
    },
  );
  return entry;
}

/**
 * Loads the histogram for a search whose records query is `request.rows`.
 *
 * The records query runs first. If it returned fewer rows than its LIMIT, it
 * returned every match and the histogram is derived from those rows, with no
 * second scan. Otherwise, or if it failed, the histogram query runs once the
 * records are in, and only while the histogram is shown.
 *
 * Exception: when the latest records answer was for the same criteria and
 * filled the same or a larger LIMIT (a refresh or a new time range), matches
 * are likely plentiful, so the histogram query starts with the records, as it
 * always did before. If the records then hold every match after all, the
 * derived histogram is used and the query is cancelled.
 *
 * The result, or the request in flight, is kept for the same criteria and
 * bounds, so changing the limit or hiding and showing the histogram does not
 * scan again. `signal` cancels only this call. A server request is cancelled
 * when a call with other criteria or bounds arrives, when the records make it
 * unnecessary, or by `releaseHistogram`.
 */
export function loadHistogram(
  store: HistogramStore,
  request: HistogramRequest | undefined,
  signal: AbortSignal,
): Promise<HistogramAggregate | undefined> {
  if (!request) {
    releaseHistogram(store);
    return Promise.resolve(undefined);
  }
  const { client, criteria, bounds, timestampField, limit, show, rows } = request;
  const settledRows = !rows.loading && !rows.error ? rows.data : undefined;
  if (settledRows) store.full = settledRows.length >= limit ? { criteria, limit } : undefined;
  const derived =
    settledRows &&
    settledRows.length < limit &&
    criteria.timestamp === quoteIdentifier(timestampField)
      ? histogramFromRows(settledRows, timestampField, bounds)
      : undefined;
  const entry = store.entry;
  if (
    entry?.criteria === criteria &&
    entry.bounds === bounds &&
    !entry.controller.signal.aborted &&
    !derived
  )
    return untilAborted(entry.result, signal);
  releaseHistogram(store);
  if (derived) {
    const result = Promise.resolve(derived);
    store.entry = { criteria, bounds, controller: new AbortController(), result, settled: true };
    return result;
  }
  if (!show) return Promise.resolve(undefined);
  // Until the records answer, it is unknown whether the histogram query is needed.
  const full = store.full;
  if (rows.loading && !(full && sameCriteria(full.criteria, criteria) && limit <= full.limit))
    return untilAborted(new Promise<never>(() => {}), signal);
  return untilAborted(query(store, client, criteria, bounds).result, signal);
}
