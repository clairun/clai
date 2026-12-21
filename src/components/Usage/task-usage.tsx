import { memo, useState } from 'react';
import type { UsageQuery } from '../../assistant/usage';
import { TaskScope } from './task-scope';
import { UsageSummary } from './usage-summary';
import { useUsage } from './use-usage';
import styles from './usage.module.css';

type TaskUsageProps = { workspaceId: string; taskId: string };
export const TaskUsage = memo(function TaskUsage({ workspaceId, taskId }: TaskUsageProps) {
  const [query, setQuery] = useState<Extract<UsageQuery, { view: 'taskLifetime' }>>(() => ({
    workspaceIds: [workspaceId], view: 'taskLifetime', task: { ids: [taskId], descendants: false },
  }));
  const { report, error, status, loading, cancel, action } = useUsage(query);
  return (
    <section className={styles.task} aria-label="Task token usage">
      <div className={styles.row}>
        <span role="status">
          {report && <><UsageSummary report={report} view="task" /> · </>}
          All recorded history{!error && ` · ${status}`}
        </span>
        {error && <span role="alert">Couldn’t load usage. {error}</span>}
        <TaskScope descendants={query.task.descendants}
          onChange={(descendants) => setQuery({ ...query, task: { ...query.task, descendants } })} />
        <button type="button" onClick={loading ? cancel : () => setQuery({ ...query })}>{action}</button>
      </div>
      {report?.writeLossPossible && <strong>Some observations could not be saved. </strong>}
      Earlier, interrupted or unsaved work may be absent.
    </section>
  );
});
