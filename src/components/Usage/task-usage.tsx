import { memo, useEffect, useId, useRef, useState } from 'react';
import type { UsageQuery, UsageReport } from '../../assistant/usage';
import { TaskScope } from './task-scope';
import { count, UsageSummary } from './usage-summary';
import { useUsage } from './use-usage';
import styles from './task-usage.module.css';

const compact = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 1 });
function tokens(value: string) {
  return compact.format(BigInt(value)).toLowerCase();
}

const details = [
  ['cacheRead', 'Cached', 'Input read from cache'],
  ['cacheWrite', 'Written', 'Input written to cache'],
  ['reasoning', 'Reasoning', 'Output used for reasoning'],
] as const;

type SnapshotProps = { report: UsageReport; status: string };
function Snapshot({ report, status }: SnapshotProps) {
  const { counts, writeLossPossible } = report;
  const { input, output, missing, counted } = counts;
  const id = useId();
  const tooltip = useRef<HTMLSpanElement>(null);
  const [hovered, setHovered] = useState(false);
  const [focused, setFocused] = useState(false);
  const [dismissed, setDismissed] = useState(false);
  const visible = (hovered || focused) && !dismissed;
  useEffect(() => {
    if (!visible) return;
    // Hover leaves focus elsewhere. Consume Escape before it reaches that control.
    function handleEscape(event: KeyboardEvent) {
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopPropagation();
      setDismissed(true);
    }
    window.addEventListener('keydown', handleEscape, true);
    return () => window.removeEventListener('keydown', handleEscape, true);
  }, [visible]);
  const measured = input !== null && output !== null;
  return (
    <span className={styles.snapshot} tabIndex={0} role="group" aria-label="Token counts"
      aria-describedby={id}
      onKeyDown={(event) => {
        const node = tooltip.current;
        if (!visible || !node || node.scrollHeight <= node.clientHeight) return;
        switch (event.key) {
          case 'ArrowDown': node.scrollTop += 32; break;
          case 'ArrowUp': node.scrollTop -= 32; break;
          case 'Home': node.scrollTop = 0; break;
          case 'End': node.scrollTop = node.scrollHeight; break;
          default: return;
        }
        event.preventDefault();
        event.stopPropagation();
      }}
      onFocus={() => { setFocused(true); setDismissed(false); }}
      onBlur={() => setFocused(false)}
      onMouseEnter={() => { setHovered(true); setDismissed(false); }}
      onMouseLeave={() => setHovered(false)}>
      <span className={styles.metrics} aria-hidden="true">
        {measured ? <>
          <span>↑ {tokens(input)}</span><span>↓ {tokens(output)}</span>
          {details.map(([key, label]) => {
            const detail = counts[key];
            return <span key={key} className={styles[key]}>
              {label} {detail ? tokens(detail.value) : '—'}{detail && detail.reporters !== counted && '+'}
            </span>;
          })}
        </> : <span>{missing === '0' ? 'No usage recorded' : 'Not reported'}</span>}
        {missing !== '0' && <strong>Gaps</strong>}
        {writeLossPossible && <strong>Unsaved</strong>}
      </span>
      <span ref={tooltip} id={id} role="tooltip" className={styles.tooltip} data-visible={visible}>
        All recorded history · {status}<br />
        <UsageSummary report={report} view="task" /><br />
        ↑ Input sent {count(input)} · ↓ Output received {count(output)}<br />
        {details.map(([key, , explanation]) => {
          const detail = counts[key];
          return <span key={key}>{explanation} {detail ? <>{count(detail.value)} ({detail.reporters} of {counted})</> : '— Not reported'}<br /></span>;
        })}
        {writeLossPossible && <strong>Some observations could not be saved. </strong>}
        Earlier, interrupted or unsaved work may be absent.
        Claude Code counts may miss interrupted or retried requests.
        Codex counts may omit automatic compaction and interrupted requests.
      </span>
    </span>
  );
}

type TaskUsageProps = { workspaceId: string; taskId: string };
export const TaskUsage = memo(function TaskUsage({ workspaceId, taskId }: TaskUsageProps) {
  const [query, setQuery] = useState<Extract<UsageQuery, { view: 'taskLifetime' }>>(() => ({
    workspaceIds: [workspaceId], view: 'taskLifetime', task: { ids: [taskId], descendants: false },
  }));
  const { report, error, status, loading, cancel, action } = useUsage(query);
  return (
    <section className={styles.task} aria-label="Task token usage">
      <div role="status" className={styles.result}>
        {report && <Snapshot report={report} status={status} />}
        {!report && !error && status}
        {error && <span role="alert">Couldn’t load usage. {error}</span>}
      </div>
      <div className={styles.controls}>
        <TaskScope variant="header" descendants={query.task.descendants}
          onChange={(descendants) => setQuery({ ...query, task: { ...query.task, descendants } })} />
        <button type="button" aria-label={action} title={action}
          onClick={loading ? cancel : () => setQuery({ ...query })}>
          {report ? <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor"
            strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d="M20 11a8 8 0 1 0-2 7M20 5v6h-6" />
          </svg> : action}
        </button>
      </div>
    </section>
  );
});
