const MINUTE_MS = 60_000;

/**
 * Request-body bounds for a query whose SQL already filters the exact range
 * `[startTime, endTime)` itself.
 *
 * The server scans whole minutes and truncates an end that is in the past and
 * not on a whole minute down to its minute (`query_end_bound` in
 * `crates/parseable-common/src/time.rs`), so sending the exact end drops the
 * files of the minute that contains it. Callers that filter exactly are meant
 * to send the end rounded up to the minute (`ceil_to_minute` there).
 *
 * The start is floored and the end ceiled to whole UTC minutes; a bound already
 * on a whole minute keeps its instant. Rounding works on epoch
 * milliseconds, so the result does not depend on the viewer's time zone or on
 * DST. Never use this for a query that relies on the body alone to filter.
 *
 * It runs during render, so it never throws: bounds that do not parse, or an
 * empty or reversed range, are returned unchanged for the SQL builder (which
 * uses `timeBounds`) to reject.
 */
export function wholeMinuteBounds(bounds: { startTime: string; endTime: string }) {
  const start = Date.parse(bounds.startTime),
    end = Date.parse(bounds.endTime);
  if (!Number.isFinite(start) || !Number.isFinite(end) || start >= end) return bounds;
  return {
    startTime: new Date(Math.floor(start / MINUTE_MS) * MINUTE_MS).toISOString(),
    endTime: new Date(Math.ceil(end / MINUTE_MS) * MINUTE_MS).toISOString(),
  };
}
