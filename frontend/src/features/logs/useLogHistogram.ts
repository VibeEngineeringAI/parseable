import { useCallback, useEffect, useRef, useState } from 'react';
import { useAsync } from '../../hooks/useAsync';
import {
  loadHistogram,
  releaseHistogram,
  type HistogramRows,
  type HistogramStore,
} from '../../lib/logHistogram';
import type { Bounds, HistogramAggregate, LogCriteria } from '../../lib/logQuery';
import type { ParseableClient } from '../../lib/types';

/**
 * The Logs histogram, derived from the records when they hold every match and
 * queried from the server otherwise (see `loadHistogram`). `rows` is the
 * records query for the same criteria, bounds and limit.
 */
export function useLogHistogram({
  client,
  ready,
  criteria,
  bounds,
  timestampField,
  limit,
  show,
  rows,
}: {
  client: Pick<ParseableClient, 'query'>;
  ready: boolean;
  criteria?: LogCriteria;
  bounds: Bounds;
  timestampField: string;
  limit: number;
  show: boolean;
  rows: HistogramRows;
}) {
  const store = useRef<HistogramStore>({});
  useEffect(() => {
    const current = store.current;
    return () => releaseHistogram(current);
  }, []);
  const { data: rowsData, loading: rowsLoading, error: rowsError } = rows;
  const histogram = useAsync(
    useCallback(
      (signal) =>
        loadHistogram(
          store.current,
          ready && criteria
            ? {
                client,
                criteria,
                bounds,
                timestampField,
                limit,
                show,
                rows: { data: rowsData, loading: rowsLoading, error: rowsError },
              }
            : undefined,
          signal,
        ),
      [
        client,
        ready,
        criteria,
        bounds,
        timestampField,
        limit,
        show,
        rowsData,
        rowsLoading,
        rowsError,
      ],
    ),
  );
  // A new limit or a re-shown histogram restarts the loader, which answers the
  // same criteria and bounds from the store. Keep showing the histogram meanwhile.
  const [known, setKnown] = useState<{
    criteria: LogCriteria;
    bounds: Bounds;
    aggregate: HistogramAggregate;
  }>();
  if (ready && criteria && histogram.data && known?.aggregate !== histogram.data)
    setKnown({ criteria, bounds, aggregate: histogram.data });
  const held =
    ready && known && known.criteria === criteria && known.bounds === bounds
      ? known.aggregate
      : undefined;
  return {
    ...histogram,
    data: histogram.error ? undefined : (histogram.data ?? held),
    loading: histogram.loading && !held,
  };
}
