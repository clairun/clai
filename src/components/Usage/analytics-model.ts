import type {
  AnalyticsQuery, Detail, SeriesBucket, UsageAnalytics, UsageBucket, UsageCounts, UsageFacet, UsageOption, UsageSplit,
  UsageStatus,
} from '../../assistant/usage';

const HOUR = 3600000;
export const DAY = 24 * HOUR;
// 1 January 1970 was a Thursday. The offset starts weeks on Monday.
const buckets = {
  hour: { size: HOUR, offset: 0 },
  day: { size: DAY, offset: 0 },
  week: { size: 7 * DAY, offset: 3 * DAY },
};
// Limits of the backend.
const MAX_SLOTS = 400;
export const MAX_SELECTED = 100;

export const measures = {
  total: 'Total tokens', input: 'Input', output: 'Output', cacheRead: 'Cached', reasoning: 'Reasoning',
  observations: 'Observations',
};
export type Measure = keyof typeof measures;
export const facetLabels: Record<UsageFacet, string> = {
  provider: 'Provider', model: 'Model', purpose: 'Purpose', task: 'Task', status: 'Reporting status',
};
export const facetNames = Object.keys(facetLabels) as UsageFacet[];

export const keyId = (key: string[] | null) => JSON.stringify(key);

// ── View state ──

export type TimeRange = { fromMs: number; toMs: number };
// Labels are kept so that a selected value can be shown without a report.
export type Selection = Record<UsageFacet, UsageOption[]>;
export const noSelection: Selection = { provider: [], model: [], purpose: [], task: [], status: [] };
export type Split = 'none' | 'tokenType' | UsageSplit;

type ReadState = TimeRange & {
  workspaceId: string;
  days: number; // Length of a range that ends today. 0 is a custom range.
  selected: Selection;
  descendants: boolean;
  bucket: 'auto' | UsageBucket;
  split: Split;
};
type ViewState = { measure: Measure; breakdown: UsageFacet };
export type AnalyticsState = ReadState & ViewState & {
  query: AnalyticsQuery; // Each new object is one read, as in useUsage. Only `read` replaces it.
};
export type AnalyticsChange =
  | { type: 'show'; change: Partial<ViewState> }
  | { type: 'read'; change: Partial<Omit<ReadState, 'split'>> } // Without changes, a refresh.
  | { type: 'toggle'; facet: UsageFacet; option: UsageOption } // Ignored for a value over the limit.
  | { type: 'split'; split: Split };

export function analyticsReducer(state: AnalyticsState, action: AnalyticsChange & { now: number }): AnalyticsState {
  switch (action.type) {
    case 'show': return { ...state, ...action.change };
    case 'read': return read({ ...state, ...action.change }, action.now);
    case 'toggle': {
      const selected = toggle(state.selected, action.facet, action.option);
      return selected === state.selected ? state : read({ ...state, selected }, action.now);
    }
    case 'split': {
      const next = { ...state, split: action.split };
      return splitBy(state.split) || splitBy(action.split) ? read(next, action.now) : next;
    }
  }
}

export function initialState(workspaceId: string, now = Date.now()): AnalyticsState {
  return read({
    workspaceId, days: 7, fromMs: 0, toMs: 0, selected: noSelection, descendants: false, bucket: 'auto', split: 'model',
    measure: 'total', breakdown: 'model',
  }, now);
}

function read(state: Omit<AnalyticsState, 'query'>, now: number): AnalyticsState {
  const today = (Math.floor(now / DAY) + 1) * DAY;
  const next = state.days ? { ...state, fromMs: today - state.days * DAY, toMs: today } : state;
  return { ...next, query: toQuery(next) };
}

// Chat without a task has a key of one part. It is not a task ID and does not count.
const limited = ({ key }: UsageOption) => key.length > 1;
export const isFull = (options: UsageOption[]) => options.filter(limited).length >= MAX_SELECTED;
export const canAdd = (options: UsageOption[], option: UsageOption) => !limited(option) || !isFull(options);

export function toggle(selected: Selection, facet: UsageFacet, option: UsageOption): Selection {
  const { key, label } = option;
  const others = selected[facet].filter((item) => keyId(item.key) !== keyId(key));
  const removed = others.length < selected[facet].length;
  if (!removed && !canAdd(others, option)) return selected;
  return { ...selected, [facet]: removed ? others : [...others, { key, label }] };
}

function splitBy(split: Split) {
  return split === 'none' || split === 'tokenType' ? undefined : split;
}

function toQuery(state: ReadState): AnalyticsQuery {
  const { workspaceId, fromMs, toMs, selected, descendants, split } = state;
  const bucket = bucketSize(state, state.bucket);
  const keys = (facet: UsageFacet) => (selected[facet].length ? selected[facet].map(({ key }) => key) : undefined);
  const tasks = keys('task');
  return {
    workspaceIds: [workspaceId], view: 'analytics', fromMs, toMs,
    models: keys('model'),
    providers: keys('provider'),
    purposes: keys('purpose')?.flat() as AnalyticsQuery['purposes'],
    statuses: keys('status')?.flat() as UsageStatus[] | undefined,
    tasks: tasks && {
      ids: tasks.flatMap(([, id]) => id ?? []), standalone: tasks.some((key) => key.length === 1), descendants,
    },
    series: bucket && { bucket, splitBy: splitBy(split) },
  };
}

// ── Time ──

function bucketStart(ms: number, bucket: UsageBucket) {
  const { size, offset } = buckets[bucket];
  return Math.floor((ms + offset) / size) * size - offset;
}

// The backend counts every bucket the range touches, also those it only covers in part.
function touchedBuckets({ fromMs, toMs }: TimeRange, bucket: UsageBucket) {
  return Math.ceil((toMs - bucketStart(fromMs, bucket)) / buckets[bucket].size);
}

export function offeredBuckets(range: TimeRange) {
  return {
    hour: range.toMs - range.fromMs <= 3 * DAY,
    day: touchedBuckets(range, 'day') <= MAX_SLOTS,
    week: touchedBuckets(range, 'week') <= MAX_SLOTS,
  };
}

// Undefined when even weeks do not fit.
export function bucketSize(range: TimeRange, chosen: 'auto' | UsageBucket): UsageBucket | undefined {
  const offered = offeredBuckets(range);
  if (chosen !== 'auto' && offered[chosen]) return chosen;
  const days = (range.toMs - range.fromMs) / DAY;
  if (days <= 2) return 'hour';
  if (days <= 62) return 'day';
  return offered.week ? 'week' : undefined;
}

const format = (options: Intl.DateTimeFormatOptions) => new Intl.DateTimeFormat('en-US', { timeZone: 'UTC', ...options });
const time = format({ hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const monthDay = format({ month: 'short', day: 'numeric' });
const monthYear = format({ month: 'short', year: 'numeric' });
const fullDate = format({ month: 'short', day: 'numeric', year: 'numeric' });
const weekday = format({ weekday: 'short', month: 'short', day: 'numeric', year: 'numeric' });

export const formatRange = ({ fromMs, toMs }: TimeRange) => `${fullDate.formatRange(fromMs, toMs - DAY)} (UTC)`;

function slotTitle(startMs: number, bucket: UsageBucket) {
  if (bucket === 'week') return `Week of ${fullDate.format(startMs)}`;
  return bucket === 'hour' ? `${weekday.format(startMs)}, ${time.format(startMs)}` : weekday.format(startMs);
}

// One place on the time axis. Without counts, nothing was recorded, which is not a zero.
export type Slot = Partial<SeriesBucket> & TimeRange & { title: string; label: string; future: boolean };

export function fillSlots({ bucket, buckets: recorded }: NonNullable<UsageAnalytics['series']>, range: TimeRange, readMs: number) {
  const { size } = buckets[bucket];
  const long = range.toMs - range.fromMs > MAX_SLOTS * DAY;
  const axis = bucket === 'hour' ? time : long ? monthYear : monthDay;
  const byStart = new Map(recorded.map((item) => [item.startMs, item]));
  const slots: Slot[] = [];
  for (let startMs = bucketStart(range.fromMs, bucket); startMs < range.toMs; startMs += size) {
    const fromMs = Math.max(startMs, range.fromMs);
    const toMs = Math.min(startMs + size, range.toMs);
    let note = '';
    if (startMs <= readMs && readMs < toMs) note = ' (so far)';
    else if (toMs - fromMs < size) note = ' (part of week)';
    slots.push({
      ...byStart.get(startMs), fromMs, toMs, future: startMs > readMs,
      title: slotTitle(startMs, bucket) + note, label: axis.format(startMs),
    });
  }
  return slots;
}

// ── Counts ──

export type Field = Measure | 'cacheWrite' | 'missing';
// A number as shown. A null value is unknown; `missing` other than '0' makes it a lower bound.
export type Cell = { value: string | null; missing: string; reported?: string };

export function valueOf(counts: UsageCounts, field: Field): string | null {
  if (field === 'observations') return String(BigInt(counts.counted) + BigInt(counts.missing));
  const value = counts[field];
  return typeof value === 'string' ? value : (value?.value ?? null);
}

export function cellOf(counts: UsageCounts, field: Field): Cell {
  const detail = field === 'cacheRead' || field === 'cacheWrite' || field === 'reasoning' ? counts[field] : undefined;
  return {
    value: valueOf(counts, field),
    missing: field === 'observations' || field === 'missing' ? '0' : counts.missing,
    reported: detail && detail.reporters !== counts.counted ? `${detail.reporters} of ${counts.counted}` : undefined,
  };
}

export const isEmpty = ({ counted, missing }: UsageCounts) => counted === '0' && missing === '0';

// Unknown values sort last in both directions.
export function compareCounts(a: UsageCounts, b: UsageCounts, field: Field, descending = true) {
  const [x, y] = [valueOf(a, field), valueOf(b, field)];
  if (x === null || y === null) return Number(x === null) - Number(y === null);
  const difference = BigInt(x) - BigInt(y);
  if (!difference) return 0;
  return difference > 0n === descending ? -1 : 1;
}

export function addCounts(list: UsageCounts[]): UsageCounts {
  const add = (values: string[]) => String(values.reduce((sum, value) => sum + BigInt(value), 0n));
  const known = (field: 'input' | 'output' | 'total') => {
    const values = list.flatMap((counts) => counts[field] ?? []);
    return values.length ? add(values) : null;
  };
  const result: UsageCounts = {
    input: known('input'), output: known('output'), total: known('total'),
    counted: add(list.map(({ counted }) => counted)), missing: add(list.map(({ missing }) => missing)), gaps: {},
  };
  for (const field of ['cacheRead', 'cacheWrite', 'reasoning', 'partialInput', 'partialOutput'] as const) {
    const details: Detail[] = list.flatMap((counts) => counts[field] ?? []);
    if (details.length) {
      result[field] = { value: add(details.map(({ value }) => value)), reporters: add(details.map(({ reporters }) => reporters)) };
    }
  }
  for (const kind of ['unsupported', 'absent', 'invalid', 'interrupted', 'ambiguous', 'partial'] as const) {
    const values = list.flatMap(({ gaps }) => gaps?.[kind] ?? []);
    if (values.length) result.gaps = { ...result.gaps, [kind]: add(values) };
  }
  return result;
}

const compact = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 1 });
// A lower bound rounds down: 1.26M with gaps is "1.2M+", because "1.3M+" could be false.
export function compactCount(value: string, lowerBound = false) {
  let number = BigInt(value);
  if (!lowerBound) return compact.format(number);
  if (number >= 1000n) {
    const step = 10n ** BigInt(Math.floor((value.length - 1) / 3) * 3 - 1);
    number -= number % step;
  }
  return `${compact.format(number)}+`;
}

// ── Chart series ──

// `counts` is set for a value of the split, which has gaps of its own.
export type Part = Cell & { counts?: UsageCounts };
export type ChartSeries = {
  id: string;
  label: string;
  option?: UsageOption; // The filter value behind the series, if it has one.
  cell: (slot: Slot) => Part | undefined;
};

const inputTypes = [['cacheRead', 'Cached input'], ['cacheWrite', 'Cache-written input'], ['otherInput', 'Other input']] as const;
const outputTypes = [['reasoning', 'Reasoning output'], ['otherOutput', 'Other output']] as const;
const tokenTypes = { total: [...inputTypes, ...outputTypes], input: inputTypes, output: outputTypes };
export const hasTokenTypes = (measure: Measure): measure is keyof typeof tokenTypes => measure in tokenTypes;

function tokenTypeCell(counts: UsageCounts, type: (typeof tokenTypes.total)[number][0]): Cell {
  if (type !== 'otherInput' && type !== 'otherOutput') return cellOf(counts, type);
  const [whole, parts] = type === 'otherInput'
    ? [counts.input, [counts.cacheRead, counts.cacheWrite]] : [counts.output, [counts.reasoning]];
  const rest = whole && parts.reduce((left, part) => left - BigInt(part?.value ?? 0), BigInt(whole));
  return { value: rest === null ? null : String(rest), missing: counts.missing };
}

export function chartSeries(series: NonNullable<UsageAnalytics['series']>, measure: Measure, split: Split): ChartSeries[] {
  if (series.splitBy) {
    const partCell = (id: string) => ({ parts }: Slot) => {
      const part = parts?.find(({ key }) => keyId(key) === id);
      return part && { ...cellOf(part.counts, measure), counts: part.counts };
    };
    const named = series.keys.map((option): ChartSeries => {
      const id = keyId(option.key);
      return { id, label: option.label, option, cell: partCell(id) };
    });
    const other = { id: keyId(null), label: `Other (${series.otherValues})`, cell: partCell(keyId(null)) };
    return series.otherValues ? [...named, other] : named;
  }
  if (split === 'tokenType' && hasTokenTypes(measure)) {
    return tokenTypes[measure].map(([id, label]) => ({
      id, label, cell: ({ counts }) => counts && tokenTypeCell(counts, id),
    }));
  }
  // The number of observations without counts is known, so it can be drawn to scale.
  if (measure === 'observations') {
    return [
      { id: 'counted', label: 'With counts', cell: ({ counts }) => counts && { value: counts.counted, missing: '0' } },
      { id: 'missing', label: 'Without counts', cell: ({ counts }) => counts && cellOf(counts, 'missing') },
    ];
  }
  return [{ id: measure, label: measures[measure], cell: ({ counts }) => counts && cellOf(counts, measure) }];
}

// A series that stays visible keeps its colour. New ones take the first free colour.
export function assignColors(ids: string[], previous: Record<string, number>, available: number) {
  const colors: Record<string, number> = {};
  for (const id of ids) if (previous[id] !== undefined) colors[id] = previous[id];
  const free = Array.from({ length: available }, (_, index) => index).filter((index) => !Object.values(colors).includes(index));
  for (const id of ids) colors[id] ??= free.shift() ?? 0;
  return colors;
}
