import { useMemo, useState } from 'react';
import { Button } from '../../components/ui';
import { parseSampleValue, seriesLabel } from '../../lib/promql';
import type { HistogramBucket, HistogramSeries } from '../../lib/types';
import type { QueryResult } from './helpers';

export function bucketLabel([rule, low, high]: HistogramBucket) {
  return `${rule === 1 || rule === 3 ? '[' : '('}${low}, ${high}${rule === 0 || rule === 3 ? ']' : ')'}`;
}

export function histogramResults(results: QueryResult[], kind: 'range' | 'instant') {
  return results.flatMap((row) => {
    const data = row[kind];
    if (!data || !('histogramSeries' in data)) return [];
    return (data.histogramSeries ?? [])
      .filter((series) => series.samples.length)
      .map((series) => ({
        ...series,
        label: `${results.length > 1 ? row.id + ': ' : ''}${seriesLabel(series.metric, { keepName: true })}`,
      }));
  });
}

export function histogramRows(series: ReturnType<typeof histogramResults>) {
  return series.flatMap(({ label, samples }) =>
    samples.map(([time, sample]) => ({
      Series: label,
      Time: new Date(time * 1000).toISOString(),
      Count: sample.count,
      Sum: sample.sum,
      Buckets:
        sample.buckets.map((bucket) => `${bucketLabel(bucket)}: ${bucket[3]}`).join(' · ') ||
        'Empty',
    })),
  );
}

const pageSize = 20;
function WindowControls({
  name,
  page,
  length,
  change,
}: {
  name: string;
  page: number;
  length: number;
  change: (n: number) => void;
}) {
  if (length <= pageSize) return null;
  return (
    <div className="inline">
      <Button size="sm" variant="ghost" disabled={!page} onClick={() => change(page - 1)}>
        Previous {name}
      </Button>
      <span>
        {page * pageSize + 1}–{Math.min((page + 1) * pageSize, length)} of {length}
      </span>
      <Button
        size="sm"
        variant="ghost"
        disabled={(page + 1) * pageSize >= length}
        onClick={() => change(page + 1)}
      >
        Next {name}
      </Button>
    </div>
  );
}

export function HistogramHeatmap({ label, samples }: HistogramSeries & { label: string }) {
  const [timePage, setTimePage] = useState(0);
  const [bucketPage, setBucketPage] = useState(0);
  const { columns, intervals, max } = useMemo(() => {
    const bounds = new Map<string, HistogramBucket>();
    let max = 0;
    const columns = samples
      .map(([time, sample]) => {
        const counts = new Map<string, string>();
        for (const bucket of sample.buckets) {
          const id = bucketLabel(bucket);
          bounds.set(id, bucket);
          counts.set(id, bucket[3]);
          const n = Math.abs(parseSampleValue(bucket[3]));
          if (Number.isFinite(n)) max = Math.max(max, n);
        }
        return { time, counts };
      })
      .sort((a, b) => a.time - b.time);
    const intervals = [...bounds]
      .sort(
        ([, a], [, b]) =>
          parseSampleValue(b[1]) - parseSampleValue(a[1]) ||
          parseSampleValue(b[2]) - parseSampleValue(a[2]) ||
          a[0] - b[0],
      )
      .map(([id]) => id);
    return { columns, intervals, max };
  }, [samples]);
  const t = Math.min(timePage, Math.max(0, Math.ceil(columns.length / pageSize) - 1));
  const b = Math.min(bucketPage, Math.max(0, Math.ceil(intervals.length / pageSize) - 1));
  const visible = columns.slice(t * pageSize, (t + 1) * pageSize);
  return (
    <figure className="metrics-heatmap" aria-label={`Histogram heatmap for ${label}`}>
      <figcaption>
        <strong>{label}</strong>
        <span className="muted">Bucket population · peak magnitude {max}</span>
      </figcaption>
      {intervals.length ? (
        <div className="table-scroll">
          <table>
            <caption className="sr-only">
              Bucket population by time, UTC. A dash means the interval was absent from the sample.
            </caption>
            <thead>
              <tr>
                <th scope="col">Bucket / UTC</th>
                {visible.map(({ time }) => (
                  <th key={time} scope="col">
                    <time
                      dateTime={new Date(time * 1000).toISOString()}
                      title={new Date(time * 1000).toISOString()}
                    >
                      {new Date(time * 1000).toISOString().slice(11, 19)}
                    </time>
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {intervals.slice(b * pageSize, (b + 1) * pageSize).map((id) => (
                <tr key={id}>
                  <th scope="row">{id}</th>
                  {visible.map(({ time, counts }) => {
                    const count = counts.get(id);
                    const intensity =
                      max && count ? Math.min(1, Math.abs(parseSampleValue(count)) / max) : 0;
                    return (
                      <td
                        key={time}
                        style={
                          count === undefined
                            ? undefined
                            : {
                                backgroundColor: `color-mix(in srgb, var(--color-primary) ${12 + (Number.isFinite(intensity) ? intensity : 1) * 45}%, transparent)`,
                              }
                        }
                      >
                        {count ?? '—'}
                      </td>
                    );
                  })}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <p>No populated buckets</p>
      )}
      <WindowControls name="times" page={t} length={columns.length} change={setTimePage} />
      <WindowControls name="buckets" page={b} length={intervals.length} change={setBucketPage} />
    </figure>
  );
}
