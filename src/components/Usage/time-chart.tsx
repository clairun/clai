import { useState } from 'react';
import type { UsageAnalytics, UsageBucket, UsageOption } from '../../assistant/usage';
import {
  assignColors, cellOf, chartSeries, facetLabels, fillSlots, hasTokenTypes, keyId, measures, offeredBuckets,
  type ChartSeries, type Measure, type Slot, type Split, type TimeRange,
} from './analytics-model';
import { emptySlot, PartCount, Swatch, TimeChartPlot } from './time-chart-plot';
import { cellCount, gaps, noMatches } from './usage-summary';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';
import table from './usage.module.css';

const palette = [1, 2, 5, 4, 12, 11, 7].map((n) => `var(--chart-color-${n})`);
const OTHER = 'var(--chart-color-8)';
const sizes = { auto: 'Auto', hour: 'Hour', day: 'Day', week: 'Week' };

type DataProps = { slots: Slot[]; series: ChartSeries[]; measure: Measure; bucket: UsageBucket; caption: string };
function ChartData({ slots, series, measure, bucket, caption }: DataProps) {
  const parts = series.length > 1 ? series : [];
  return (
    <div className={table.scroll} role="region" aria-label="Chart data" tabIndex={0}>
      <table>
        <caption>{caption}</caption>
        <thead><tr>{[sizes[bucket], ...parts.map(({ label }) => label), measures[measure], 'Gaps'].map((column, index) => (
          <th key={index} scope="col">{column}</th>
        ))}</tr></thead>
        <tbody>
          {slots.map((slot) => (
            <tr key={slot.fromMs}>
              <th scope="row">{slot.title}</th>
              {slot.counts ? <>
                {parts.map(({ id, cell }) => {
                  const part = cell(slot);
                  return <td key={id}>{part ? <PartCount part={part} /> : noMatches}</td>;
                })}
                <td>{cellCount(cellOf(slot.counts, measure))}</td>
                <td>{gaps(slot.counts) || '—'}</td>
              </> : <td colSpan={parts.length + 2}>{emptySlot(slot)}</td>}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

type ChartProps = {
  report: UsageAnalytics;
  range: TimeRange;
  measure: Measure;
  split: Split;
  bucket: 'auto' | UsageBucket;
  onSplitChange: (split: Split) => void;
  onBucketChange: (bucket: 'auto' | UsageBucket) => void;
  onPick: (option: UsageOption) => void; // A value of the property the report is split by.
  onZoom: (range: TimeRange) => void;
};
export function TimeChart({
  report, range, measure, split, bucket, onSplitChange, onBucketChange, onPick, onZoom,
}: ChartProps) {
  const [asTable, setAsTable] = useState(false);
  const [highlight, setHighlight] = useState<string>();
  const [colors, setColors] = useState<Record<string, number>>({});
  const data = report.series;
  const series = data ? chartSeries(data, measure, split) : [];
  const ids = series.map(({ id }) => id).filter((id) => id !== keyId(null));
  // Kept between reports, so that filtering does not recolour the series that stay.
  if (ids.some((id) => colors[id] === undefined)) setColors(assignColors(ids, colors, palette.length));
  const color = (id: string) => palette[colors[id] ?? -1] ?? OTHER;
  const highlighted = ids.length > 0 && series.some(({ id }) => id === highlight) ? highlight : undefined;

  const title = `${measures[measure]}${data ? ` per ${data.bucket}` : ' over time'}`;
  const slots = data ? fillSlots(data, range, report.sources[0]?.readMs ?? range.toMs) : [];
  const offered = offeredBuckets(range);
  const splits: [Split, string][] = [
    ['none', 'Nothing'], ...(hasTokenTypes(measure) ? [['tokenType', 'Token type'] as [Split, string]] : []),
    ...(['model', 'provider', 'purpose', 'task'] as const).map((facet): [Split, string] => [facet, facetLabels[facet]]),
  ];
  return (
    <section className={`${form.panel} ${styles.panel}`} aria-label="Usage over time">
      <div className={styles.panelHeader}>
        <h3 className={form.panelTitle}>{title}</h3>
        <span className={form.panelMeta}>UTC</span>
        {data && <div className={styles.controls}>
          <label className={styles.split}>Split by<select className={form.select}
            value={splits.some(([value]) => value === split) ? split : 'none'}
            onChange={(event) => onSplitChange(event.target.value as Split)}>
            {splits.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select></label>
          <div className={`${form.segmented} ${styles.tabs}`} role="group" aria-label="Bar size">
            {(['auto', 'hour', 'day', 'week'] as const).map((size) => (
              <button key={size} type="button" className={form.segment} aria-pressed={size === bucket}
                disabled={size !== 'auto' && !offered[size]} onClick={() => onBucketChange(size)}>{sizes[size]}</button>
            ))}
          </div>
          <button type="button" className={form.quietButton} onClick={() => setAsTable(!asTable)}>
            {asTable ? 'Show as chart' : 'Show as table'}
          </button>
        </div>}
      </div>
      <div className={styles.panelBody}>
        {!data && <p>Range too long to chart. Choose about 7 and a half years or less.</p>}
        {data && asTable && <ChartData slots={slots} series={series} measure={measure} bucket={data.bucket} caption={`${title} (UTC)`} />}
        {data && !asTable && <>
          <TimeChartPlot slots={slots} series={series} measure={measure} highlighted={highlighted} color={color}
            label={`${title}. Use the arrow keys to read the bars.`}
            // A single bar already is the whole range.
            onPick={onPick} onZoom={data.bucket === 'hour' || slots.length === 1 ? undefined : onZoom} />
          <div className={styles.legend}>
            {series.length > 1 && series.map(({ id, label }) => (
              <button key={id} type="button" title={`Highlight ${label}`} aria-pressed={id === highlighted}
                onClick={() => setHighlight(id === highlighted ? undefined : id)}>
                <Swatch id={id} color={color(id)} />
                <span className={styles.name}>{label}</span>
              </button>
            ))}
            {measure !== 'observations' && (
              <span><span className={styles.hatch} />Hatched, “+” or “?”: counts missing. The height is not an estimate.</span>
            )}
          </div>
        </>}
      </div>
    </section>
  );
}
