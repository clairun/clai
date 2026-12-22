import { invoke } from '@tauri-apps/api/core';

export type UsageWorkspace = { id: string; title: string };

// The full workspace list opens each database to populate activity counts.
export function listUsageWorkspaces() {
  return invoke<UsageWorkspace[]>('assistant_usage_workspaces');
}

type TaskFilter = { ids: string[]; descendants: boolean };
export type ReportFilters = {
  fromMs: number;
  toMs: number;
  task?: TaskFilter | null;
  model?: string[];
  provider?: string[];
  purpose?: 'chat' | 'summary';
  groupBy: 'task' | 'model' | 'workspace' | 'day' | 'purpose' | 'provider';
};
export type UsageQuery = { workspaceIds: [string] } & (
  | ReportFilters
  | { view: 'taskLifetime'; task: TaskFilter }
);
export type GapKind = 'unsupported' | 'absent' | 'invalid' | 'interrupted' | 'ambiguous' | 'partial';
export type UsageOption = { key: string[]; label: string };
export type Detail = { value: string; reporters: string };
export type UsageCounts = {
  input: string | null;
  output: string | null;
  total: string | null;
  counted: string;
  missing: string;
  cacheRead?: Detail;
  cacheWrite?: Detail;
  reasoning?: Detail;
  gaps?: Partial<Record<GapKind, string>>;
  partialInput?: Detail;
  partialOutput?: Detail;
};
type SourceFailure = 'unavailable' | 'upgradeRequired' | 'timeout';
export type UsageReport = {
  requestId: string;
  counts: UsageCounts;
  groups: (UsageOption & { counts: UsageCounts })[];
  sources: { id: string; status: 'ok' | SourceFailure; readMs: number | null }[];
  writeLossPossible: boolean;
  chat: string | null;
  summaries: string | null;
  chatMissing: string;
  summaryMissing: string;
  options: { tasks: UsageOption[]; models: UsageOption[]; providers: UsageOption[] };
};

type Key = string[];
export type UsageFacet = 'model' | 'provider' | 'purpose' | 'task' | 'status';
export type UsageStatus = 'counted' | GapKind;
export type UsageBucket = 'hour' | 'day' | 'week';
export type UsageSplit = Exclude<UsageFacet, 'status'>;

// An absent filter means "all". The backend rejects an empty list.
export type AnalyticsQuery = {
  workspaceIds: [string];
  view: 'analytics';
  fromMs: number; // UTC, inclusive
  toMs: number; // UTC, exclusive
  models?: Key[]; // [protocol, 'reported' | 'requested', model] or [protocol, 'unknown' | 'mixed']
  providers?: Key[]; // [connection, 'api' | 'cli']
  purposes?: ('chat' | 'summary')[];
  statuses?: UsageStatus[];
  tasks?: { ids: string[]; standalone: boolean; descendants: boolean };
  series?: { bucket: UsageBucket; splitBy?: UsageSplit };
};

export type FacetValue = {
  key: Key; // As in the query. Tasks are [workspace, task], or [workspace] for chat without a task.
  label: string;
  counts: UsageCounts; // Rows with this value that pass the filters of every other facet.
  included: boolean; // Whether this value passes the filter of its own facet.
};
export type FacetValues = {
  values: FacetValue[]; // Included first, then by total tokens, observations and key.
  more: number; // Values that exist but are not listed.
  rest?: UsageCounts; // Sum of the unlisted values that are included.
};
export type SeriesBucket = {
  startMs: number; // UTC start of the hour, the day, or the week from Monday.
  counts: UsageCounts;
  parts?: { key: Key | null; counts: UsageCounts }[]; // In the order of `keys`. A null key is Other, last.
};
export type UsageAnalytics = {
  requestId: string;
  sources: UsageReport['sources'];
  writeLossPossible: boolean;
  counts: UsageCounts;
  facets: Record<UsageFacet, FacetValues>;
  series?: {
    bucket: UsageBucket;
    splitBy?: UsageSplit;
    keys: UsageOption[]; // Values with a series of their own.
    otherValues: number; // Values folded into Other.
    buckets: SeriesBucket[]; // Ascending. A bucket without rows is absent, not zero.
  };
};
export type UsageFailure = {
  code: 'invalidQuery' | 'cancelled' | 'tooManyGroups' | 'overflow' | SourceFailure;
};

export function readUsage(query: UsageQuery, requestId: string): Promise<UsageReport>;
export function readUsage(query: AnalyticsQuery, requestId: string): Promise<UsageAnalytics>;
export async function readUsage(query: UsageQuery | AnalyticsQuery, requestId: string) {
  const report = await invoke<UsageReport | UsageAnalytics>('assistant_usage_report', { query: { ...query, requestId } });
  const source = report?.sources?.[0];
  if (report?.requestId !== requestId || source?.id !== query.workspaceIds[0] || source.status !== 'ok') {
    throw { code: source?.status ?? 'unavailable' };
  }
  return report;
}

export async function cancelUsage(requestId: string) {
  await invoke<void>('assistant_cancel_usage_report', { requestId });
}
