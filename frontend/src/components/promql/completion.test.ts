import { describe, expect, it, vi } from 'vitest';
import { parser } from '@prometheus-io/lezer-promql';
import {
  createMetadataClient,
  filterSupportedCompletions,
  quoteCompletionName,
  type PromqlMetadataSource,
} from './completion';

function source(): PromqlMetadataSource {
  return {
    metricNames: vi.fn(async () => ['system.cpu.load_average.1m', 'histogram_quantile']),
    labelNames: vi.fn(async () => ['host', 'service.name']),
    labelValues: vi.fn(async () => ['gateway']),
  };
}

describe('PromQL completion', () => {
  it('filters unsupported functions, aggregations, modifiers and snippets without filtering metadata', () => {
    const options = [
      { label: 'rate', type: 'function' },
      { label: 'absent', type: 'function' },
      { label: 'label_join', type: 'function' },
      { label: 'label_replace', type: 'function' },
      { label: 'predict_linear', type: 'function' },
      { label: 'clamp', type: 'function' },
      { label: 'histogram_count', type: 'function' },
      { label: 'histogram_sum', type: 'function' },
      { label: 'histogram_avg', type: 'function' },
      { label: 'histogram_fraction', type: 'function' },
      { label: 'histogram_stddev', type: 'function' },
      { label: 'histogram_quantile', type: 'function' },
      { label: 'sum', type: 'keyword', detail: 'aggregation' },
      { label: 'sort', type: 'function' },
      { label: 'sort_desc', type: 'function' },
      { label: 'bottomk', type: 'keyword', detail: 'aggregation' },
      { label: 'quantile', type: 'keyword', detail: 'aggregation' },
      { label: 'count_values', type: 'keyword', detail: 'aggregation' },
      { label: 'quantile_over_time', type: 'function' },
      { label: 'stddev_over_time', type: 'function' },
      { label: 'stdvar_over_time', type: 'function' },
      { label: 'topk(5, sum(rate(vector[5m])))', type: 'function', detail: 'snippet' },
      { label: 'topk', type: 'keyword', detail: 'aggregation' },
      { label: 'sum(rate(vector[5m]))', type: 'function', detail: 'snippet' },
      { label: 'histogram_quantile(0.99, vector)', type: 'function', detail: 'snippet' },
      { label: 'on', type: 'keyword' },
      { label: 'group_left', type: 'keyword' },
      { label: 'offset' },
      { label: '@' },
      { label: 'start()', type: 'keyword' },
      { label: 'end()', type: 'keyword' },
      { label: 'and' },
      { label: 'or', type: 'keyword' },
      { label: 'unless' },
      { label: 'group_right', type: 'keyword' },
      { label: '</' },
      { label: 'histogram_quantile', type: 'constant' },
      { label: 'offset', type: 'text' },
    ];
    expect(filterSupportedCompletions(options).map((option) => option.label)).toEqual([
      'rate',
      'absent',
      'label_join',
      'label_replace',
      'predict_linear',
      'clamp',
      'histogram_count',
      'histogram_sum',
      'histogram_avg',
      'histogram_fraction',
      'histogram_quantile',
      'sum',
      'sort',
      'sort_desc',
      'bottomk',
      'quantile',
      'count_values',
      'quantile_over_time',
      'stddev_over_time',
      'stdvar_over_time',
      'topk(5, sum(rate(vector[5m])))',
      'topk',
      'sum(rate(vector[5m]))',
      'histogram_quantile(0.99, vector)',
      'on',
      'group_left',
      'offset',
      '@',
      'start()',
      'end()',
      'and',
      'or',
      'unless',
      'group_right',
      'histogram_quantile',
      'offset',
    ]);
  });

  it('inserts dotted metrics as quoted selectors and dotted labels as quoted names', () => {
    expect(
      quoteCompletionName({ label: 'system.cpu.load_average.1m', type: 'constant' }, false).apply,
    ).toBe('{"system.cpu.load_average.1m"}');
    expect(quoteCompletionName({ label: 'service.name', type: 'constant' }, true).apply).toBe(
      '"service.name"',
    );
    expect(
      quoteCompletionName({ label: 'service.name', type: 'constant' }, true, 'content').apply,
    ).toBe('service.name');
    const legacy = { label: 'cpu_total', type: 'constant' };
    expect(quoteCompletionName(legacy, false)).toBe(legacy);
    expect(quoteCompletionName(legacy, true, 'name').apply).toBe('"cpu_total"');
    const tree = parser.parse('{"system.cpu.load_average.1m","service.name"="gateway"}');
    let errors = 0;
    tree.iterate({
      enter: (node) => {
        if (node.type.isError) errors++;
      },
    });
    expect(errors).toBe(0);
  });

  it('shares in-flight metadata, expires it after 60 seconds, and swallows failures', async () => {
    vi.useFakeTimers();
    try {
      const metadata = source();
      const client = createMetadataClient(metadata);
      await Promise.all([client.metricNames(), client.metricNames('system')]);
      expect(metadata.metricNames).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(60_000);
      await client.metricNames();
      expect(metadata.metricNames).toHaveBeenCalledTimes(2);
      metadata.labelValues = vi.fn(async () => {
        throw new Error('Forbidden');
      });
      expect(await client.labelValues('host')).toEqual([]);
      expect(await client.metricMetadata()).toEqual({});
      expect(await client.series('metric')).toEqual([]);
      expect(await client.flags()).toEqual({});
      client.destroy?.();
    } finally {
      vi.useRealTimers();
    }
  });

  it('aborts pending metadata on disposal', async () => {
    let signal: AbortSignal | undefined;
    const metadata = source();
    metadata.metricNames = vi.fn((requestSignal) => {
      signal = requestSignal;
      return new Promise<string[]>((_, reject) =>
        requestSignal?.addEventListener('abort', () => reject(new Error('Aborted'))),
      );
    });
    const client = createMetadataClient(metadata);
    const pending = client.metricNames();
    await Promise.resolve();
    client.destroy?.();
    expect(signal?.aborted).toBe(true);
    expect(await pending).toEqual([]);
  });
});
