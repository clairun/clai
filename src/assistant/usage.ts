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
  gaps?: Partial<Record<'unsupported' | 'absent' | 'invalid' | 'interrupted' | 'ambiguous' | 'partial', string>>;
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
export type UsageFailure = {
  code: 'invalidQuery' | 'cancelled' | 'tooManyGroups' | 'overflow' | SourceFailure;
};

export async function readUsage(query: UsageQuery, requestId: string) {
  const report = await invoke<UsageReport>('assistant_usage_report', { query: { ...query, requestId } });
  const source = report?.sources?.[0];
  if (report?.requestId !== requestId || source?.id !== query.workspaceIds[0] || source.status !== 'ok') {
    throw { code: source?.status ?? 'unavailable' };
  }
  return report;
}

export async function cancelUsage(requestId: string) {
  await invoke<void>('assistant_cancel_usage_report', { requestId });
}
