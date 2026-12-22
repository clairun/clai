import type { UsageCounts, UsageReport } from '../../assistant/usage';
import { formatCount } from '../../utils/formatCount';
import { cellOf, compactCount, type Cell, type Measure } from './analytics-model';
import styles from './usage.module.css';

function exactCount(value: string, capped: boolean) {
  return Number.isSafeInteger(Number(value))
    ? formatCount(Number(value), capped)
    : BigInt(value).toLocaleString() + (capped ? '+' : '');
}

export function count(value: string | null, missing = '0', format = exactCount) {
  if (value === null) return <><span aria-hidden="true">—</span><span className={styles.sr}>Not reported</span></>;
  const capped = missing !== '0';
  const text = format(value, capped);
  if (!capped) return text;
  return <><span aria-hidden="true">{text}</span><span className={styles.sr}>{text.slice(0, -1)} or more</span></>;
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
  if (counts.counted === '0' && counts.missing === '0') return 'no matches';
  const cell = cellOf(counts, measure);
  if (cell.value === null) return counts.missing === '0' ? 'not reported' : `not reported, ${plural(counts.missing, 'gap')}`;
  return measure === 'observations' ? plural(cell.value, 'observation') : `${countWords({ ...cell, reported: undefined })} tokens`;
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

type SummaryProps = { report: UsageReport; view: 'task' | 'settings' };
export function UsageSummary({ report, view }: SummaryProps) {
  const { counts, chat, chatMissing, summaries, summaryMissing } = report;
  const observations = BigInt(counts.counted) + BigInt(counts.missing);
  const settings = view === 'settings';
  if (!observations) return <span>No usage recorded for {settings ? 'these filters' : 'this task'}.</span>;
  return (
    <span>
      <strong>{settings && 'Total '}{count(counts.total, counts.missing)} tokens</strong>
      {settings && <> · Input {count(counts.input)} · Output {count(counts.output)}</>}
      {' · '}Chat {count(chat, chatMissing)} · {settings ? 'Summaries' : 'Compaction'} {count(summaries, summaryMissing)}
      {settings && <> · {observations.toLocaleString()} {observations === 1n ? 'observation' : 'observations'}</>}
      {counts.missing !== '0' && <> · {counts.missing} missing ({gaps(counts)})</>}
    </span>
  );
}
