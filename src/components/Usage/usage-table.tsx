import { useState } from 'react';
import type { UsageCounts, UsageOption } from '../../assistant/usage';
import { cellOf, compareCounts, keyId, type Field } from './analytics-model';
import { cellCount, gaps } from './usage-summary';
import styles from './usage.module.css';

const columns: [Field, string][] = [
  ['input', 'Input'], ['cacheRead', 'Cached'], ['cacheWrite', 'Cache written'], ['output', 'Output'],
  ['reasoning', 'Reasoning'], ['total', 'Total'], ['observations', 'Observations'], ['missing', 'Gaps'],
];

type Row = UsageOption & { counts: UsageCounts };
type TableProps = {
  rows: Row[];
  rest?: { label: string; counts: UsageCounts }; // Sum of the values that are not listed. Always last.
  group: string;
  caption: string;
};
export function UsageTable({ rows, rest, group, caption }: TableProps) {
  const [sort, setSort] = useState<{ column: Field | 'label'; descending: boolean }>({ column: 'total', descending: true });
  const { column, descending } = sort;
  const sorted = [...rows].sort((a, b) => (column === 'label'
    ? a.label.localeCompare(b.label) * (descending ? -1 : 1)
    : compareCounts(a.counts, b.counts, column, descending)));

  function header(id: Field | 'label', label: string) {
    const active = column === id;
    const direction = descending ? 'descending' : 'ascending';
    return (
      <th key={id} scope="col" aria-sort={active ? direction : 'none'}>
        <button type="button" className={styles.sort}
          onClick={() => setSort({ column: id, descending: active ? !descending : id !== 'label' })}>
          {label}{active && <span aria-hidden="true">{descending ? ' ↓' : ' ↑'}</span>}
        </button>
      </th>
    );
  }
  const cells = (counts: UsageCounts) => columns.map(([field]) => (
    <td key={field}>{field === 'missing' ? gaps(counts) || '—' : cellCount(cellOf(counts, field))}</td>
  ));
  return (
    <div className={styles.scroll} role="region" aria-label="Usage breakdown" tabIndex={0}>
      <table>
        <caption>Usage by {group.toLowerCase()}, {caption}</caption>
        <thead><tr>{header('label', group)}{columns.map(([field, label]) => header(field, label))}</tr></thead>
        <tbody>
          {sorted.map(({ key, label, counts }) => (
            <tr key={keyId(key)}><th scope="row">{label}</th>{cells(counts)}</tr>
          ))}
          {rest && <tr><th scope="row">{rest.label}</th>{cells(rest.counts)}</tr>}
        </tbody>
      </table>
    </div>
  );
}
