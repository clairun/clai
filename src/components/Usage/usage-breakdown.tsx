import type { CSSProperties } from 'react';
import type { FacetValues, UsageCounts, UsageFacet, UsageOption } from '../../assistant/usage';
import {
  addCounts, canAdd, cellOf, compareCounts, facetLabels, facetNames, isEmpty, keyId, valueOf, type Measure,
} from './analytics-model';
import { describeCounts, plural, shortCount } from './usage-summary';
import { UsageTable } from './usage-table';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';

const TOP = 7;

type BarProps = { label: string; counts: UsageCounts; measure: Measure; max: number };
function BarContent({ label, counts, measure, max }: BarProps) {
  const { value, missing, reported } = cellOf(counts, measure);
  const style = { '--share': Number(value ?? 0) / (max || 1) } as CSSProperties;
  return <>
    <span className={styles.name}>{label}</span>
    <span className={styles.track} aria-hidden="true">
      {value !== null && <span className={styles.fill} style={style} />}
      {(value === null || missing !== '0') && <span className={styles.hatch} data-unknown={value === null} />}
    </span>
    <span className={styles.amount}>
      {shortCount(value, missing)}
      {reported && <small>{reported}</small>}
      {missing !== '0' && <small>{plural(missing, 'gap')}</small>}
    </span>
  </>;
}

type BreakdownProps = {
  facet: UsageFacet;
  values: FacetValues;
  selected: UsageOption[];
  measure: Measure;
  caption: string;
  onFacetChange: (facet: UsageFacet) => void;
  onToggle: (option: UsageOption) => void;
};
export function UsageBreakdown({ facet, values, selected, measure, caption, onFacetChange, onToggle }: BreakdownProps) {
  const { rest, restValues } = values;
  // The table gets the order of the report, so that its ties do not depend on the measure.
  const rows = values.values.filter(({ included, counts }) => included && !isEmpty(counts));
  const ranked = [...rows].sort((a, b) => compareCounts(a.counts, b.counts, measure));
  // One more bar takes no more room than an Other that holds one value.
  const top = rows.length === TOP + 1 && !rest ? ranked : ranked.slice(0, TOP);
  const folded = ranked.slice(top.length).map(({ counts }) => counts);
  if (rest) folded.push(rest);
  const other = folded.length > 0 && {
    label: `Other (${(rows.length - top.length + restValues).toLocaleString()})`, counts: addCounts(folded),
  };
  const max = Math.max(...[...top, ...(other ? [other] : [])].map(({ counts }) => Number(valueOf(counts, measure) ?? 0)));
  const ticked = new Set(selected.map(({ key }) => keyId(key)));
  return (
    <section className={`${form.panel} ${styles.panel}`} aria-label="Breakdown">
      <div className={styles.panelHeader}>
        <h3 className={form.panelTitle}>Breakdown</h3>
        <div className={`${form.segmented} ${styles.tabs}`} role="group" aria-label="Break down by">
          {facetNames.map((name) => (
            <button key={name} type="button" className={form.segment} aria-pressed={name === facet}
              onClick={() => onFacetChange(name)}>{facetLabels[name]}</button>
          ))}
        </div>
      </div>
      <div className={styles.bars}>
        {top.map(({ key, label, counts }) => (
          <button key={keyId(key)} type="button" className={styles.bar} title={`Filter by ${label}`}
            aria-label={`${label}, ${describeCounts(counts, measure)}`} aria-pressed={ticked.has(keyId(key))}
            disabled={!ticked.has(keyId(key)) && !canAdd(selected, { key, label })}
            onClick={() => onToggle({ key, label })}>
            <BarContent label={label} counts={counts} measure={measure} max={max} />
          </button>
        ))}
        {other && <div className={styles.bar} data-other><BarContent {...other} measure={measure} max={max} /></div>}
      </div>
      <UsageTable rows={rows} group={facetLabels[facet]} caption={caption}
        rest={rest && { label: `Other (${restValues.toLocaleString()})`, counts: rest }} />
    </section>
  );
}
