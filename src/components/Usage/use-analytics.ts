import { useState } from 'react';
import type { AnalyticsQuery, UsageAnalytics } from '../../assistant/usage';
import { useUsage } from './use-usage';

// A report with the query it answers, which can be older than the current one.
export type ShownReport = { query: AnalyticsQuery; report: UsageAnalytics };

// While a read runs, `shown` is the last report of the same workspace. Cancelling or failing drops it.
export function useAnalytics(query: AnalyticsQuery | null) {
  const { report, ...usage } = useUsage(query);
  const [last, setLast] = useState<ShownReport>();
  const reusable = usage.loading && last?.query.workspaceIds[0] === query?.workspaceIds[0] ? last : undefined;
  const shown = query && report ? { query, report } : reusable;
  if (shown?.report !== last?.report) setLast(shown);
  return { ...usage, shown, updating: usage.loading && !!shown };
}
