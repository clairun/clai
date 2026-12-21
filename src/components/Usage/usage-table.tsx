import type { Detail, UsageReport } from '../../assistant/usage';
import { count, gaps } from './usage-summary';
import styles from './usage.module.css';

function detail(value: Detail | undefined, measured: string) {
  if (!value) return count(null);
  return <>{count(value.value)}{value.reporters !== measured && <small>{value.reporters} of {measured}</small>}</>;
}

type TableProps = { report: UsageReport; group: string; caption: string; workspaceLabel?: string };
export function UsageTable({ report, group, caption, workspaceLabel }: TableProps) {
  return (
    <div className={styles.scroll} role="region" aria-label="Usage breakdown" tabIndex={0}>
      <table>
        <caption>Usage by {group.toLowerCase()}, {caption}</caption>
        <thead><tr>
          {[group, 'Input', 'Cached', 'Cache written', 'Output', 'Reasoning', 'Total', 'Gaps'].map((column) => (
            <th key={column} scope="col">{column}</th>
          ))}
        </tr></thead>
        <tbody>
          {report.groups.map(({ key, label, counts }) => (
            <tr key={JSON.stringify(key)}>
              <th scope="row">{workspaceLabel ?? label}</th>
              <td>{count(counts.input)}</td>
              <td>{detail(counts.cacheRead, counts.counted)}</td>
              <td>{detail(counts.cacheWrite, counts.counted)}</td>
              <td>{count(counts.output)}</td>
              <td>{detail(counts.reasoning, counts.counted)}</td>
              <td>{count(counts.total, counts.missing)}</td>
              <td>{gaps(counts) || '—'}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
