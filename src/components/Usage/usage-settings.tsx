import { useEffect, useId, useReducer, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { useMatch } from 'react-router';
import { listUsageWorkspaces, type UsageFacet, type UsageOption, type UsageWorkspace } from '../../assistant/usage';
import {
  analyticsReducer, facetLabels, facetNames, formatRange, initialState, isFull, MAX_SELECTED, noSelection, type AnalyticsChange,
} from './analytics-model';
import { FacetRail, FilterChips } from './facet-rail';
import { TimeRangePicker } from './time-range-picker';
import { useAnalytics } from './use-analytics';
import { UsageResults } from './usage-results';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';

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

const coverage = (
  <details className={styles.coverage}>
    <summary>What these numbers cover</summary>
    <p>Direct API counts are whatever
      the provider reports, at any endpoint. A provider that reports none shows a gap.
      Counts reported by OpenRouter may include estimates. CLI
      counts are supported only for Claude Code, as it reports them for any endpoint, and for Codex app-server
      chat with the built-in openai provider and no configured endpoint override. Codex exec chat and standalone Codex
      summaries are unsupported.
      Summaries include manual and automatic compaction.</p>
    <p>Earlier, interrupted or unsaved work may be absent. A + marks a lower bound when counts are missing.
      Claude Code counts may miss interrupted or retried requests.
      Codex counts may omit automatic compaction and interrupted requests.
      Cached and written tokens are part of input. Reasoning is part of output.
      Agents can query usage metadata in workspace history and send it to their model provider.</p>
  </details>
);

type ReportProps = { workspaces: UsageWorkspace[]; initial: string };
function Report({ workspaces, initial }: ReportProps) {
  const [state, dispatch] = useReducer(analyticsReducer, initial, initialState);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const filtersId = useId();
  const statusRow = useRef<HTMLDivElement>(null);
  const results = useRef<HTMLDivElement>(null);
  const returnTo = useRef<HTMLElement | null>(null);
  const { query, selected, descendants, measure } = state;
  // A deleted workspace leaves the list, which clears its numbers and labels.
  const workspace = workspaces.find(({ id }) => id === state.workspaceId);
  const { shown, updating, loading, status, action, error, cancel } = useAnalytics(workspace ? query : null);
  const full = facetNames.filter((facet) => isFull(selected[facet]));
  const filterCount = Object.values(selected).flat().length;

  useEffect(() => {
    if (loading) return;
    // Does nothing for a control that the new results do not have.
    if (document.activeElement === statusRow.current) returnTo.current?.focus({ preventScroll: true });
    returnTo.current = null;
  }, [loading]);

  function update(change: AnalyticsChange) {
    const next = { ...change, now: Date.now() };
    // The results turn inert during a read and would drop the focus. The status row holds it: on Cancel,
    // a second Enter would cancel the read.
    const reads = analyticsReducer(state, next).query !== query;
    if (reads && results.current?.contains(document.activeElement)) {
      returnTo.current = document.activeElement as HTMLElement;
      statusRow.current?.focus({ preventScroll: true });
    }
    dispatch(next);
  }
  const toggle = (facet: UsageFacet, option: UsageOption) => update({ type: 'toggle', facet, option });

  return (
    <div className={styles.page}>
      <div>Token counts as reported by providers, Claude Code or Codex. <strong>Not a bill.</strong></div>
      {workspace && <>
        <div className={styles.toolbar}>
          <button type="button" className={`${form.secondaryButton} ${styles.filtersButton}`} aria-expanded={filtersOpen}
            aria-controls={filtersId} onClick={() => setFiltersOpen(!filtersOpen)}>
            Filters{filterCount > 0 && ` (${filterCount})`}
          </button>
          <TimeRangePicker days={state.days} range={query}
            onDaysChange={(days) => update({ type: 'read', change: { days, bucket: 'auto' } })}
            onRangeChange={(range) => update({ type: 'read', change: { ...range, days: 0, bucket: 'auto' } })} />
        </div>
        <div ref={statusRow} className={`${styles.toolbar} ${styles.statusRow}`} role="group" aria-label="Report" tabIndex={-1}>
          <span role="status">
            {updating ? 'Updating…' : !error && `${workspace.title} · ${formatRange(query)} · ${status}`}
            {full.map((facet) => ` ${facetLabels[facet]}: ${MAX_SELECTED} selected, the most one filter takes. Remove one to add another.`)}
          </span>
          {error && <span role="alert">Couldn’t load usage for {workspace.title}. {error}</span>}
          <button type="button" className={form.quietButton}
            onClick={loading ? cancel : () => update({ type: 'read', change: {} })}>{action}</button>
        </div>
        <FilterChips facets={shown?.report.facets} selected={selected} descendants={descendants} fallback={statusRow}
          onRemove={toggle} onClear={() => update({ type: 'read', change: { selected: noSelection } })} />
        {selected.model.length > 0 && <div>Only matching labels included. Unknown and requested models are separate.</div>}
      </>}
      <div className={styles.columns}>
        <div id={filtersId} className={styles.filters} data-open={filtersOpen || !workspace}>
          <label className={styles.workspace}>Workspace<select className={form.select} value={workspace?.id ?? ''}
            onChange={(event) => update({ type: 'read', change: {
              workspaceId: event.target.value, selected: { ...selected, provider: [], model: [], task: [] }, descendants: false,
            } })}>
            <option value="">{placeholder}</option>
            {workspaces.map(({ id, title }) => <option key={id} value={id}>{title}</option>)}
          </select></label>
          {workspace && <FacetRail key={workspace.id} facets={shown?.report.facets} selected={selected} descendants={descendants}
            measure={measure} updating={updating}
            onToggle={toggle} onDescendantsChange={(next) => update({ type: 'read', change: { descendants: next } })} />}
        </div>
        {!workspace && <span role="status">Select a workspace.</span>}
        {workspace && <div ref={results} className={styles.results} role="region" aria-label="Usage" aria-busy={loading} inert={updating}>
          {loading && !shown && <div className={styles.skeleton} />}
          {shown?.report.writeLossPossible && <div role="alert">Some observations could not be saved.</div>}
          {shown && <UsageResults shown={shown} state={state} title={workspace.title} onChange={update} />}
        </div>}
      </div>
      {coverage}
    </div>
  );
}
