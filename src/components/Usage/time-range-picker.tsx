import { useId, useState } from 'react';
import { DAY, type TimeRange } from './analytics-model';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';

const presets: [number, string][] = [[1, 'Today'], [7, '7 days'], [30, '30 days'], [90, '90 days']];
const iso = (ms: number) => new Date(ms).toISOString().slice(0, 10);

type PickerProps = {
  days: number; // 0 is a custom range.
  range: TimeRange;
  onDaysChange: (days: number) => void;
  onRangeChange: (range: TimeRange) => void;
};
export function TimeRangePicker({ days, range, onDaysChange, onRangeChange }: PickerProps) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState<{ base: string; from: string; to: string }>();
  const errorId = useId();
  const custom = editing || !days;
  // A draft belongs to the range it started from. Zooming into a bar replaces both.
  const base = `${range.fromMs}-${range.toMs}`;
  const dates = draft?.base === base ? draft : { base, from: iso(range.fromMs), to: iso(range.toMs - DAY) };
  const invalid = dates.to < dates.from && !!dates.to;
  return (
    <>
      <div className={`${form.segmented} ${styles.tabs}`} role="group" aria-label="Time range">
        {presets.map(([length, label]) => (
          <button key={length} type="button" className={form.segment} aria-pressed={!custom && days === length}
            onClick={() => { setEditing(false); setDraft(undefined); onDaysChange(length); }}>{label}</button>
        ))}
        <button type="button" className={form.segment} aria-pressed={custom} onClick={() => setEditing(true)}>Custom</button>
      </div>
      {custom && <form className={styles.toolbar} onSubmit={(event) => {
        event.preventDefault();
        if (!invalid) onRangeChange({ fromMs: Date.parse(dates.from), toMs: Date.parse(dates.to) + DAY });
      }}>
        <label>From (UTC) <input type="date" className={form.input} required min="1970-01-01" max="9999-12-31"
          value={dates.from} onChange={(event) => setDraft({ ...dates, from: event.target.value })} /></label>
        <label>To (UTC, inclusive) <input type="date" className={form.input} required min="1970-01-01" max="9999-12-31"
          value={dates.to} aria-invalid={invalid} aria-describedby={invalid ? errorId : undefined}
          onChange={(event) => setDraft({ ...dates, to: event.target.value })} /></label>
        <button type="submit" className={form.secondaryButton} disabled={invalid}>Apply</button>
        {invalid && <span role="alert" id={errorId}>End date is before start date.</span>}
      </form>}
    </>
  );
}
