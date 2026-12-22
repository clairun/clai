import type { UsageCounts } from '../../assistant/usage';
import { cellOf, measures, type Measure } from './analytics-model';
import { count, exactCount, shortCount } from './usage-summary';
import styles from './analytics.module.css';

function note(counts: UsageCounts, measure: Measure) {
  if (measure === 'observations') return counts.missing !== '0' && <>{count(counts.missing)} without counts</>;
  const { value, reported } = cellOf(counts, measure);
  if (value === null) return 'Not reported';
  if (reported) return `Reported by ${reported}`;
  return counts.missing !== '0' && 'At least, see gaps';
}

type HeadlineProps = { counts: UsageCounts; measure: Measure; onMeasureChange: (measure: Measure) => void };
export function UsageHeadline({ counts, measure, onMeasureChange }: HeadlineProps) {
  return (
    <div className={styles.headline} role="group" aria-label="Measure shown in the charts">
      {(Object.keys(measures) as Measure[]).map((item) => {
        const { value, missing } = cellOf(counts, item);
        return (
          <button key={item} type="button" className={styles.tile} aria-pressed={item === measure}
            onClick={() => onMeasureChange(item)}>
            <span>{measures[item]}</span>
            <strong title={value === null ? undefined : exactCount(value, missing !== '0')}>{shortCount(value, missing)}</strong>
            <small>{note(counts, item)}</small>
          </button>
        );
      })}
    </div>
  );
}
