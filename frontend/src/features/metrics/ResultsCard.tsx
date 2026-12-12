import { useMemo, useState } from 'react';
import { Card, EmptyState, Spinner, Tabs } from '../../components/ui';
import { TimeSeriesChart } from '../../components/charts/TimeSeriesChart';
import { ApiError, promqlErrorType } from '../../lib/client';
import {
  chartResults,
  instantRows,
  rangeRows,
  type QueryResult,
  type RunSnapshot,
} from './helpers';
import { HistogramHeatmap, histogramResults, histogramRows } from './HistogramHeatmap';
import { ResultTable } from './ResultTable';

const prompt = 'Build or write a PromQL query above to plot the chart.';

type QueryError = QueryResult['errors'][number];

/** Range and instant requests for one query usually fail identically; report that once. */
function groupErrors(errors: QueryError[]) {
  const groups: Array<{ kinds: QueryError['kind'][]; error: Error }> = [];
  for (const { kind, error } of errors) {
    const same = groups.find(
      (group) =>
        group.error.message === error.message &&
        promqlErrorType(group.error) === promqlErrorType(error),
    );
    if (same) same.kinds.push(kind);
    else groups.push({ kinds: [kind], error });
  }
  return groups;
}

export function ResultsCard({
  snapshot,
  results,
}: {
  snapshot?: RunSnapshot;
  results: QueryResult[];
}) {
  const [tab, setTab] = useState('chart');
  const count = snapshot?.queries.length ?? 0;
  const chart = useMemo(() => chartResults(results, count), [results, count]);
  const instant = useMemo(() => instantRows(results, count), [results, count]);
  const range = useMemo(() => rangeRows(results, count), [results, count]);
  const histograms = useMemo(
    () => histogramResults(results, snapshot?.type === 'instant' ? 'instant' : 'range'),
    [results, snapshot?.type],
  );
  const histogramTables = useMemo(
    () =>
      (['instant', 'range'] as const).map((kind) => ({
        kind,
        rows: tab === 'table' ? histogramRows(histogramResults(results, kind)) : [],
      })),
    [results, tab],
  );
  const pending = snapshot && (!results.length || results.some((row) => row.pending > 0));
  return (
    <Card className="metrics-results-card">
      <div className="panel-heading">
        <h2>Results</h2>
        {pending && (
          <span role="status" className="inline muted">
            <Spinner size={14} />
            Running queries…
          </span>
        )}
      </div>
      {results.flatMap((row) =>
        groupErrors(row.errors).map(({ kinds, error }) => (
          <div className="metrics-query-error" role="alert" key={`${row.id}-${kinds.join('-')}`}>
            <div className="inline wrap">
              <strong>
                {row.id} ·{' '}
                {promqlErrorType(error) ??
                  (error instanceof ApiError ? `HTTP ${error.status}` : 'error')}
              </strong>
              <span>
                {kinds.length > 1
                  ? 'Range and instant'
                  : kinds[0] === 'range'
                    ? 'Range'
                    : 'Instant'}
              </span>
              {error instanceof ApiError && error.status === 403 && (
                <strong>Permission denied</strong>
              )}
            </div>
            <pre>{error.message}</pre>
          </div>
        )),
      )}
      <Tabs
        aria-label="Metrics results"
        value={tab}
        onValueChange={setTab}
        items={[
          {
            value: 'chart',
            label: 'Chart',
            content: !snapshot ? (
              <EmptyState title={prompt} />
            ) : snapshot.type === 'instant' && !histograms.length ? (
              <EmptyState
                title="The chart needs a range query."
                description="Choose Range or Both to plot results."
              />
            ) : pending && !chart.series.length && !histograms.length ? (
              <div className="loading-state">
                <Spinner label="Loading results" />
                Loading results…
              </div>
            ) : (
              <>
                {histograms.map((series) => (
                  <HistogramHeatmap key={series.label} {...series} />
                ))}
                {(chart.series.length > 0 || !histograms.length) && (
                  <TimeSeriesChart
                    timestamps={chart.timestamps}
                    series={chart.series}
                    title="PromQL range result"
                  />
                )}
              </>
            ),
          },
          {
            value: 'table',
            label: 'Table',
            content: !snapshot ? (
              <EmptyState title={prompt} />
            ) : (
              <>
                {histogramTables
                  .filter((table) => table.rows.length)
                  .map(({ kind, rows }) => (
                    <ResultTable
                      key={kind}
                      title={kind === 'range' ? 'Range histograms' : 'Instant histograms'}
                      rows={rows}
                      columns={['Series', 'Time', 'Count', 'Sum', 'Buckets']}
                      empty="No histograms"
                    />
                  ))}
                {snapshot.type !== 'range' &&
                  (instant.length > 0 || !histogramTables[0].rows.length) && (
                    <ResultTable
                      title="Instant results"
                      rows={instant}
                      columns={['Series', 'Value']}
                      empty="No instant results"
                      loading={Boolean(pending)}
                    />
                  )}
                {snapshot.type !== 'instant' &&
                  (range.length > 0 || !histogramTables[1].rows.length) && (
                    <ResultTable
                      title="Range summary"
                      rows={range}
                      columns={['Series', 'Last', 'Min', 'Max', 'Avg']}
                      empty="No data"
                      loading={Boolean(pending)}
                    />
                  )}
              </>
            ),
          },
        ]}
      />
    </Card>
  );
}
