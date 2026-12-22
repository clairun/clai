import type { UsageCounts, UsageReport } from '../../assistant/usage';
import { formatCount } from '../../utils/formatCount';
import { cellOf, compactCount, isEmpty, type Cell, type Measure } from './analytics-model';
import styles from './usage.module.css';

export function exactCount(value: string, capped: boolean) {
  return Number.isSafeInteger(Number(value))
    ? formatCount(Number(value), capped)
    : BigInt(value).toLocaleString() + (capped ? '+' : '');
}

export function count(value: string | null, missing = '0', format = exactCount) {
  if (value === null) return <><span aria-hidden="true">—</span><span className={styles.sr}>Not reported</span></>;
  const capped = missing !== '0';
  const text = format(value, capped);
  const words = exactCount(value, false) + (capped ? ' or more' : '');
  if (text === words) return text;
  return <><span aria-hidden="true">{text}</span><span className={styles.sr}>{words}</span></>;
}

// Not a gap and not a zero: no observation matches.
export const noMatches = <><span aria-hidden="true">·</span><span className={styles.sr}>No matches</span></>;

export function shortCount(value: string | null, missing?: string) {
  return count(value, missing, compactCount);
}

// The same number as `count`, for an accessible name.
export function countWords({ value, missing, reported }: Cell) {
  if (value === null) return 'not reported';
  return exactCount(value, false) + (missing === '0' ? '' : ' or more') + (reported ? ` (${reported})` : '');
}

export function cellCount({ value, missing, reported }: Cell) {
  return <>{count(value, missing)}{reported && <small>{reported}</small>}</>;
}

export function plural(value: string, noun: string) {
  return `${exactCount(value, false)} ${noun}${value === '1' ? '' : 's'}`;
}

// What stands beside a filter value, in words.
export function describeCounts(counts: UsageCounts, measure: Measure) {
  if (isEmpty(counts)) return 'no matches';
  const cell = cellOf(counts, measure);
  if (cell.value === null) return counts.missing === '0' ? 'not reported' : `not reported, ${plural(counts.missing, 'gap')}`;
  if (measure === 'observations') return plural(cell.value, 'observation');
  const { reported, ...tokens } = cell;
  return `${countWords(tokens)} tokens${reported ? `, reported by ${reported}` : ''}`;
}

export function gaps({ gaps, partialInput, partialOutput }: UsageCounts) {
  const parts = [partialInput && `input ${partialInput.value} from ${partialInput.reporters}`,
    partialOutput && `output ${partialOutput.value} from ${partialOutput.reporters}`].filter(Boolean);
  return Object.entries(gaps ?? {}).filter(([, n]) => n !== '0').map(([kind, n]) => {
    if (kind === 'absent') return `${n} not reported`;
    if (kind === 'partial' && parts.length) return `${n} partial (${parts.join(', ')})`;
    return `${n} ${kind}`;
  }).join(' · ');
}

export function UsageSummary({ report }: { report: UsageReport }) {
  const { counts, chat, chatMissing, summaries, summaryMissing } = report;
  if (isEmpty(counts)) return <span>No usage recorded for this task.</span>;
  return (
    <span>
      <strong>{count(counts.total, counts.missing)} tokens</strong>
      {' · '}Chat {count(chat, chatMissing)} · Compaction {count(summaries, summaryMissing)}
      {counts.missing !== '0' && <> · {counts.missing} missing ({gaps(counts)})</>}
    </span>
  );
}
