import { useEffect, useId, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { useMatch } from 'react-router';
import { listUsageWorkspaces, type ReportFilters, type UsageWorkspace } from '../../assistant/usage';
import { TaskScope } from './task-scope';
import { UsageFilter } from './usage-filter';
import { UsageSummary } from './usage-summary';
import { UsageTable } from './usage-table';
import { useUsage } from './use-usage';
import styles from './usage.module.css';

const DAY = 86400000;
const date = new Intl.DateTimeFormat('en-US', { timeZone: 'UTC', dateStyle: 'medium' });
const groups = { task: 'Task', model: 'Model', provider: 'Provider', purpose: 'Purpose', day: 'Day', workspace: 'Workspace' };
const iso = (ms: number) => new Date(ms).toISOString().slice(0, 10);
function preset(days: number) {
  const toMs = (Math.floor(Date.now() / DAY) + 1) * DAY;
  return { fromMs: toMs - days * DAY, toMs };
}

const placeholder = 'Select workspace';

function labelWorkspaces(items: UsageWorkspace[]) {
  // Reserve every original title before generating labels, including names like "X · A".
  const visible = (text: string) => text.trim().replace(/\s+/g, ' ');
  const seen = new Set([placeholder]);
  const duplicates = new Set<string>();
  for (const { title } of items) {
    const name = visible(title);
    if (seen.has(name)) duplicates.add(name);
    seen.add(name);
  }
  return items.map(({ id, title }) => {
    if (!duplicates.has(visible(title))) return { id, title };
    const base = `${visible(title)} · ${id}`;
    let label = base;
    for (let n = 2; seen.has(label); n++) label = `${base} (${n})`;
    seen.add(label);
    return { id, title: label };
  });
}

export default function UsageSettings() {
  const current = useMatch('/workspace/:workspaceId')?.params.workspaceId;
  const [workspaces, setWorkspaces] = useState<UsageWorkspace[]>();
  const [failed, setFailed] = useState(false);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let disposed = false;
    const deleted = new Set<string>();
    // Subscribe before listing so an older list cannot restore a removed workspace.
    const subscription = listen<{ workspaceId: string }>('workspace://deleted', ({ payload }) => {
      if (disposed) return;
      deleted.add(payload.workspaceId);
      setWorkspaces((items) => items?.filter((item) => item.id !== payload.workspaceId));
    });
    void subscription.then(async () => {
      if (disposed) return;
      const items = await listUsageWorkspaces();
      if (!disposed) setWorkspaces(labelWorkspaces(items.filter((item) => !deleted.has(item.id))));
    }).catch(() => { if (!disposed) setFailed(true); });
    return () => {
      disposed = true;
      void subscription.then((unlisten) => unlisten(), () => {});
    };
  }, [attempt]);
  if (failed) return <div role="alert">Couldn’t list workspaces. <button type="button" onClick={() => {
    setFailed(false);
    setAttempt(attempt + 1);
  }}>Try again</button></div>;
  if (!workspaces) return <span role="status">Loading workspaces…</span>;
  return <Report workspaces={workspaces} initial={workspaces.find((item) => item.id === current)?.id ?? ''} />;
}

type ReportProps = { workspaces: UsageWorkspace[]; initial: string };
function Report({ workspaces, initial }: ReportProps) {
  const [days, setDays] = useState(7);
  const [filters, setFilters] = useState<ReportFilters & { workspaceIds: [string] }>(() => ({
    ...preset(7), groupBy: 'task', workspaceIds: [initial],
  }));
  const selected = workspaces.find((item) => item.id === filters.workspaceIds[0]);
  const [workspace] = filters.workspaceIds;
  if (workspace && !selected) {
    setFilters({ ...filters, workspaceIds: [''], task: undefined, model: undefined, provider: undefined });
  }
  const [draft, setDraft] = useState<{ from: string; to: string }>();
  const dates = draft ?? { from: iso(filters.fromMs), to: iso(filters.toMs - DAY) };
  const invalid = dates.to < dates.from && !!dates.to;
  const errorId = useId();
  const query = selected && !draft ? filters : null;
  const { report, loading, status, action, error, cancel, options } = useUsage(query);
  const title = selected?.title;
  const range = `${date.formatRange(filters.fromMs, filters.toMs - DAY)} (UTC)`;

  function update(change: Partial<ReportFilters>, id = workspace) {
    setFilters({ ...filters, ...change, ...(days ? preset(days) : {}), workspaceIds: [id] });
  }
  const tasks = options?.tasks ?? [];
  const taskKey = filters.task ? [workspace, ...filters.task.ids] : undefined;
  return (
    <div className={styles.page}>
      <div>Token counts reported by providers, Claude Code or Codex. Not a bill. Direct API counts are supported only
        for native Anthropic Messages and OpenAI Chat Completions, and for OpenRouter at openrouter.ai, not its regional
        endpoints or other compatible endpoints. Counts reported by OpenRouter may include estimates. CLI
        counts are supported only for Claude Code 2.1.355, as it reports them for any endpoint, and for Codex 0.179.0
        app-server chat with the built-in openai provider and no configured endpoint override. Codex exec chat and
        standalone Codex summaries are unsupported.
        Summaries include manual and automatic compaction.</div>
      <div className={styles.row}>
        <label>Workspace<select value={workspace} onChange={(event) => {
          update({ task: undefined, model: undefined, provider: undefined }, event.target.value);
        }}>
          <option value="">{placeholder}</option>
          {workspaces.map(({ id, title }) => <option key={id} value={id}>{title}</option>)}
        </select></label>
        <label>Time<select value={days} onChange={(event) => {
          const period = Number(event.target.value);
          setDays(period);
          if (!period) return setDraft(dates);
          setDraft(undefined);
          setFilters({ ...filters, ...preset(period) });
        }}>
          <option value={1}>Today</option><option value={7}>Last 7 days</option>
          <option value={30}>Last 30 days</option><option value={0}>Custom</option>
        </select></label>
        {!days && <form className={styles.row} onSubmit={(event) => {
          event.preventDefault();
          if (invalid) return;
          setDraft(undefined);
          setFilters({ ...filters, fromMs: Date.parse(dates.from), toMs: Date.parse(dates.to) + DAY });
        }}>
          <label>From (UTC)<input type="date" required min="1970-01-01" max="9999-12-31" value={dates.from}
            onChange={(event) => setDraft({ ...dates, from: event.target.value })} /></label>
          <label>To (UTC, inclusive)<input type="date" required min="1970-01-01" max="9999-12-31" value={dates.to}
            aria-invalid={invalid} aria-describedby={invalid ? errorId : undefined}
            onChange={(event) => setDraft({ ...dates, to: event.target.value })} /></label>
          {invalid && <span role="alert" id={errorId}>End date is before start date.</span>}
          <button type="submit" disabled={invalid}>Apply</button>
        </form>}
        {workspace && <>
          <UsageFilter label="Task" options={[{ key: [workspace], label: 'Workspace chat (no task)' }, ...tasks]}
            value={filters.task === null ? [workspace] : taskKey} onChange={(key) => {
              if (!key) return update({ task: undefined });
              update({ task: key.length === 1 ? null : { ids: key.slice(1), descendants: false } });
            }} />
          {filters.task && <TaskScope descendants={filters.task.descendants} onChange={(descendants) => {
            if (filters.task) update({ task: { ...filters.task, descendants } });
          }} />}
          <UsageFilter label="Model" value={filters.model} options={options?.models} onChange={(model) => update({ model })} />
          <UsageFilter label="Provider" value={filters.provider} options={options?.providers} onChange={(provider) => update({ provider })} />
          <label>Purpose<select value={filters.purpose ?? ''}
            onChange={(event) => update({ purpose: (event.target.value || undefined) as ReportFilters['purpose'] })}>
            <option value="">All</option><option value="chat">Chat</option><option value="summary">Summary</option>
          </select></label>
          <label>Group by<select value={filters.groupBy}
            onChange={(event) => update({ groupBy: event.target.value as ReportFilters['groupBy'] })}>
            {Object.entries(groups).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
          </select></label>
        </>}
      </div>
      {!workspace && <span role="status">Select a workspace.</span>}
      {filters.model && <span>Only matching labels included. Unknown and requested models are separate.</span>}
      {query && <div className={styles.row}>
        <span role="status">{!error && `${title} · ${range} · ${status}`}</span>
        {error && <span role="alert">Couldn’t load usage for {title}. {error}</span>}
        <button type="button" onClick={loading ? cancel : () => update({})}>{action}</button>
      </div>}
      <div aria-busy={loading}>
        {loading && <div className={styles.skeleton} />}
        {report && <>
          <UsageSummary report={report} view="settings" />
          {report.writeLossPossible && <div role="alert">Some observations could not be saved.</div>}
          {report.groups.length > 0 && (
            <UsageTable report={report} group={groups[filters.groupBy]} caption={`${title}, ${range}`}
              workspaceLabel={filters.groupBy === 'workspace' ? title : undefined} />
          )}
        </>}
      </div>
      <div>
        Earlier, interrupted or unsaved work may be absent. A + marks a lower bound when counts are missing.
        Claude Code counts may miss interrupted or retried requests.
        Codex counts may omit automatic compaction and interrupted requests.
        Cached and written tokens are part of input. Reasoning is part of output.
        Agents can query usage metadata in workspace history and send it to their model provider.
      </div>
    </div>
  );
}
