import type { UsageOption } from '../../assistant/usage';

type FilterProps = {
  label: string;
  value?: string[];
  options?: UsageOption[];
  onChange: (key?: string[]) => void;
};
export function UsageFilter({ label, value, options = [], onChange }: FilterProps) {
  const selected = JSON.stringify(value) ?? '';
  const overflow = options.length > (label === 'Task' ? 501 : 500);
  const outside = selected && !options.some(({ key }) => JSON.stringify(key) === selected);
  return (
    <div>
      <label>{label}
        <select value={selected} disabled={overflow}
          onChange={(event) => onChange(options.find(({ key }) => JSON.stringify(key) === event.target.value)?.key)}>
          <option value="">{label === 'Task' ? 'All tasks' : 'All'}</option>
          {outside && <option value={selected}>{selected} (outside available options)</option>}
          {options.map(({ key, label: title }) => (
            <option key={JSON.stringify(key)} value={JSON.stringify(key)}>{title}</option>
          ))}
        </select>
      </label>
      {overflow && <>Too many options. Narrow the range.
        {value && <button type="button" onClick={() => onChange()}>Clear {label}</button>}
      </>}
    </div>
  );
}
