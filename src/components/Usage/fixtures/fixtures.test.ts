import { describe, expect, it } from 'vitest';
import type { UsageCounts } from '../../../assistant/usage';
import { fixtures } from '.';

function numbers(value: object, path = ''): [string, bigint][] {
  return Object.entries(value).flatMap(([key, item]): [string, bigint][] => {
    if (item === null) return [];
    return typeof item === 'object' ? numbers(item, `${path}${key}.`) : [[path + key, BigInt(item)]];
  });
}

function sum(list: UsageCounts[]) {
  const result: Record<string, bigint> = {};
  for (const [field, value] of list.flatMap((counts) => numbers(counts))) {
    result[field] = (result[field] ?? 0n) + value;
  }
  return result;
}

describe.each(Object.entries(fixtures))('%s fixture', (_, { report }) => {
  it.each(Object.entries(report.facets))('adds the included %s values up to the headline', (_facet, { values, rest }) => {
    const included = values.filter((value) => value.included).map((value) => value.counts);
    expect(sum(rest ? [...included, rest] : included)).toEqual(sum([report.counts]));
  });

  it('adds the buckets up to the headline, and the parts up to their bucket', () => {
    const buckets = report.series?.buckets ?? [];
    expect(sum(buckets.map(({ counts }) => counts))).toEqual(sum([report.counts]));
    for (const { counts, parts } of buckets) {
      expect(!!parts).toBe(!!report.series?.splitBy);
      if (parts) expect(sum(parts.map((part) => part.counts))).toEqual(sum([counts]));
    }
  });
});

it.each([
  ['daily', '455', '5', '3'],
  ['providerByModel', '240', '1', '3'],
  ['otherWithGaps', '351', '8', '1'],
  ['taskWithSubtasks', '0', '1', '1'],
] as const)('states the agreed %s headline', (name, total, counted, missing) => {
  expect(fixtures[name].report.counts).toMatchObject({ total, counted, missing });
});
