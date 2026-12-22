import { useEffect, useState } from 'react';
import { cancelUsage, readUsage, type ReportOf, type UsageFailure, type UsageQuery } from '../../assistant/usage';

const errors = {
  invalidQuery: 'Check the selected filters.',
  cancelled: 'Loading cancelled.',
  tooManyGroups: 'Too many distinct tasks and models in this range. Narrow the range.',
  unavailable: 'Workspace unavailable.',
  overflow: 'Counts exceed the supported range.',
  timeout: 'The read timed out.',
  upgradeRequired: 'Recorded by an older version of Clai.',
} satisfies Record<UsageFailure['code'], string>;

function failureMessage(error: unknown, { view }: UsageQuery) {
  if (error && typeof error === 'object' && 'code' in error && typeof error.code === 'string'
      && Object.hasOwn(errors, error.code)) {
    const message = errors[error.code as keyof typeof errors];
    return view === 'analytics' && error.code === 'timeout' ? `${message} Narrow the range.` : message;
  }
  return errors.unavailable;
}

type Result<Query extends UsageQuery> = { report: ReportOf<Query>; asOf: string } | { error: string };

// A fresh query object represents one explicit read, even for an identical Refresh.
export function useUsage<Query extends UsageQuery>(query: Query | null) {
  const [reply, setReply] = useState<{ query: Query; result: Result<Query> }>();
  const [cancelled, setCancelled] = useState<Query>();
  // Release labels and totals when the selection is cleared, including on deletion.
  if (!query && reply) setReply(undefined);
  if (!query && cancelled) setCancelled(undefined);
  const result = reply?.query === query ? reply?.result : undefined;
  const active = query && query !== cancelled ? query : null;
  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let pending = false;
    const requestId = crypto.randomUUID();
    // StrictMode can dispose a mount immediately, before any IPC is needed.
    queueMicrotask(async () => {
      if (disposed) return;
      pending = true;
      try {
        const report = await readUsage(active, requestId);
        const asOf = new Date(report.sources[0]?.readMs ?? Date.now()).toISOString().slice(11, 19);
        if (!disposed) setReply({ query: active, result: { report, asOf } });
      } catch (error) {
        if (!disposed) setReply({ query: active, result: { error: failureMessage(error, active) } });
      } finally {
        pending = false;
      }
    });
    return () => {
      disposed = true;
      if (pending) void cancelUsage(requestId).catch(() => console.warn('Could not cancel usage read'));
    };
  }, [active]);

  const loading = !!active && !result;
  const report = active && result && 'report' in result ? result.report : undefined;
  const error = active && result && 'error' in result ? result.error : undefined;
  const action = loading ? 'Cancel' : 'Refresh';
  const status = query === cancelled ? 'Loading cancelled.' : 'Loading usage…';
  return {
    report, error, loading,
    status: active && result && 'asOf' in result ? `As of ${result.asOf} UTC` : status,
    action: error ? 'Try again' : (query === cancelled ? 'Load usage' : action),
    cancel: () => { if (query) setCancelled(query); },
  };
}
