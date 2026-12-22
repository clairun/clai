import type { UsageCounts, UsageReport } from '../../assistant/usage';
import { formatCount } from '../../utils/formatCount';
import type { Cell } from './analytics-model';
import styles from './usage.module.css';

export function count(value: string | null, missing = '0') {
  if (value === null) return <><span aria-hidden="true">—</span><span className={styles.sr}>Not reported</span></>;
  const capped = missing !== '0';
  const text = Number.isSafeInteger(Number(value))
    ? formatCount(Number(value), capped)
    : BigInt(value).toLocaleString() + (capped ? '+' : '');
  if (!capped) return text;
  return <><span aria-hidden="true">{text}</span><span className={styles.sr}>{text.slice(0, -1)} or more</span></>;
}

export function cellCount({ value, missing, reported }: Cell) {
  return <>{count(value, missing)}{reported && <small>{reported}</small>}</>;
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
