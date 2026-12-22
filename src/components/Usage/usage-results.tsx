import type { UsageFacet, UsageOption } from '../../assistant/usage';
import {
  addCounts, formatRange, isEmpty, noSelection, toggle, valueOf, type AnalyticsChange, type AnalyticsState,
} from './analytics-model';
import { TimeChart } from './time-chart';
import type { ShownReport } from './use-analytics';
import { UsageBreakdown } from './usage-breakdown';
import { UsageHeadline } from './usage-headline';
import { gaps, plural } from './usage-summary';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';

// What the filter on the reporting status leaves out.
function StatusNotice({ query, report }: ShownReport) {
  if (!query.statuses) return null;
  const hidden = addCounts(report.facets.status.values.filter(({ included }) => !included).map(({ counts }) => counts));
  const observations = valueOf(hidden, 'observations') ?? '0';
  return (
    <p className={styles.notice}>
      Filtered by reporting status. {plural(observations, 'observation')}{hidden.counted === '0' && ' without counts'}
      {observations === '1' ? ' is' : ' are'} not shown.
    </p>
  );
}

type ResultsProps = { shown: ShownReport; state: AnalyticsState; title: string; onChange: (change: AnalyticsChange) => void };
export function UsageResults({ shown, state, title, onChange }: ResultsProps) {
  const { query, report } = shown;
  const { counts, facets, series } = report;
  const { selected, measure, breakdown, split, bucket } = state;
  const filter = (next: typeof selected) => onChange({ type: 'read', change: { selected: next } });
  const toggleOption = (facet: UsageFacet, option: UsageOption) => filter(toggle(selected, facet, option));

  if (isEmpty(counts)) {
    const filtered = Object.values(selected).some((options) => options.length > 0);
    return <>
      <StatusNotice {...shown} />
      <div className={`${form.panel} ${styles.empty}`}>
        <p>No usage recorded {filtered ? 'for these filters' : 'in this range'}. This does not mean zero.</p>
        {filtered && <button type="button" className={form.secondaryButton} onClick={() => filter(noSelection)}>Clear filters</button>}
      </div>
    </>;
  }
  const missing = facets.status.values.filter(({ key, counts: status }) => key[0] !== 'counted' && !isEmpty(status));
  return <>
    <UsageHeadline counts={counts} measure={measure}
      onMeasureChange={(next) => onChange({ type: 'show', change: { measure: next } })} />
    <StatusNotice {...shown} />
    {counts.missing !== '0' && <div className={styles.notice}>
      <span>
        <strong>{plural(counts.missing, 'observation')} without counts:</strong> {gaps(counts)}. A + marks a lower bound.
      </span>
      {!selected.status.length && <button type="button" className={form.quietButton} onClick={() => {
        // Their tokens are unknown, so only their number can be charted.
        onChange({ type: 'show', change: { measure: 'observations' } });
        filter({ ...selected, status: missing.map(({ key, label }) => ({ key, label })) });
      }}>Show only these</button>}
    </div>}
    <TimeChart report={report} range={query} measure={measure} split={split} bucket={bucket}
      onSplitChange={(next) => onChange({ type: 'split', split: next })}
      onBucketChange={(next) => onChange({ type: 'read', change: { bucket: next } })}
      onPick={(option) => { if (series?.splitBy) toggleOption(series.splitBy, option); }}
      onZoom={({ fromMs, toMs }) => onChange({ type: 'read', change: { days: 0, fromMs, toMs, bucket: 'auto' } })} />
    <UsageBreakdown facet={breakdown} values={facets[breakdown]} selected={selected[breakdown]} measure={measure}
      caption={`${title}, ${formatRange(query)}`}
      onFacetChange={(next) => onChange({ type: 'show', change: { breakdown: next } })}
      onToggle={(option) => toggleOption(breakdown, option)} />
  </>;
}
