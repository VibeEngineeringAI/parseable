import { object, strings } from './teamContract';
import type {
  HistogramSample,
  HistogramSeries,
  PromqlInstantResult,
  PromqlLabels,
  PromqlRangeResult,
  PromqlSample,
} from './types';

function labels(value: unknown): value is PromqlLabels {
  return object(value) && Object.values(value).every((label) => typeof label === 'string');
}

function sample(value: unknown): value is PromqlSample {
  return (
    Array.isArray(value) &&
    value.length === 2 &&
    typeof value[0] === 'number' &&
    Number.isFinite(value[0]) &&
    typeof value[1] === 'string'
  );
}

export function hasNativeHistograms(value: unknown): boolean {
  return (
    object(value) &&
    Array.isArray(value.result) &&
    value.result.some((row) => object(row) && ('histogram' in row || 'histograms' in row))
  );
}

export function rangeResult(value: unknown): value is PromqlRangeResult {
  return (
    object(value) &&
    value.resultType === 'matrix' &&
    Array.isArray(value.result) &&
    value.result.every(
      (series) =>
        object(series) &&
        labels(series.metric) &&
        Array.isArray(series.values) &&
        series.values.every(sample),
    )
  );
}

export function instantResult(value: unknown): value is PromqlInstantResult {
  if (!object(value)) return false;
  if (value.resultType === 'matrix') return rangeResult(value);
  if (value.resultType === 'scalar' || value.resultType === 'string') return sample(value.result);
  return (
    value.resultType === 'vector' &&
    Array.isArray(value.result) &&
    value.result.every((series) => object(series) && labels(series.metric) && sample(series.value))
  );
}

export function successEnvelope(
  value: unknown,
): value is { status: 'success'; data: unknown; warnings?: string[] } {
  return (
    object(value) &&
    value.status === 'success' &&
    Object.hasOwn(value, 'data') &&
    (value.warnings === undefined || strings(value.warnings))
  );
}

function histogramSample(value: unknown): value is HistogramSample {
  if (
    !Array.isArray(value) ||
    value.length !== 2 ||
    !Number.isFinite(value[0]) ||
    Math.abs(value[0]) > 8.64e12
  )
    return false;
  const histogram = value[1];
  return (
    object(histogram) &&
    typeof histogram.count === 'string' &&
    typeof histogram.sum === 'string' &&
    Array.isArray(histogram.buckets) &&
    histogram.buckets.every(
      (bucket: unknown) =>
        Array.isArray(bucket) &&
        bucket.length === 4 &&
        [0, 1, 2, 3].includes(bucket[0]) &&
        bucket.slice(1).every((v) => typeof v === 'string'),
    )
  );
}

/** Split mixed wire results into float and histogram series without losing either sample type. */
export function splitHistogramResult(value: unknown): unknown {
  if (!object(value) || !Array.isArray(value.result)) return value;
  const histogramSeries: HistogramSeries[] = [];
  const result = [];
  for (const row of value.result) {
    if (!object(row) || !labels(row.metric)) return null;
    if (value.resultType === 'vector' && 'histogram' in row) {
      if ('value' in row || !histogramSample(row.histogram)) return null;
      histogramSeries.push({ metric: row.metric, samples: [row.histogram] });
    } else if (value.resultType === 'matrix' && 'histograms' in row) {
      if (!Array.isArray(row.histograms) || !row.histograms.every(histogramSample)) return null;
      histogramSeries.push({ metric: row.metric, samples: row.histograms });
      if ('values' in row) {
        if (!Array.isArray(row.values) || !row.values.every(sample)) return null;
        if (row.values.length) result.push({ metric: row.metric, values: row.values });
      }
    } else {
      if ('histogram' in row || 'histograms' in row) return null;
      result.push(row);
    }
  }
  return { resultType: value.resultType, result, histogramSeries };
}
