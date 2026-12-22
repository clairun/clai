import { useId, useLayoutEffect, useRef, useState, type RefObject } from 'react';
import type { FacetValue, FacetValues, UsageAnalytics, UsageFacet, UsageOption } from '../../assistant/usage';
import { canAdd, cellOf, compareCounts, facetLabels, facetNames, isEmpty, keyId, type Measure, type Selection } from './analytics-model';
import { TaskScope } from './task-scope';
import { describeCounts, noMatches, plural, shortCount } from './usage-summary';
import form from '../Settings/SettingsForm.module.css';
import styles from './analytics.module.css';

const TOP = 6;

// A ticked value stays listed when the report does not have it.
type Row = UsageOption & Partial<FacetValue>;

function RowCount({ counts, measure }: Pick<Row, 'counts'> & { measure: Measure }) {
  if (!counts || isEmpty(counts)) return noMatches;
  const { value, missing, reported } = cellOf(counts, measure);
  return <>
    {shortCount(value, missing)}
    {value === null && missing !== '0' && <small> {plural(missing, 'gap')}</small>}
    {reported && <small className={styles.reported}>{reported}</small>}
  </>;
}

type FacetProps = {
  facet: UsageFacet;
  values?: FacetValues;
  selected: UsageOption[];
  descendants: boolean;
  measure: Measure;
  updating: boolean;
  onToggle: (facet: UsageFacet, option: UsageOption) => void;
  onDescendantsChange: (descendants: boolean) => void;
};
function Facet({ facet, values, selected, descendants, measure, updating, onToggle, onDescendantsChange }: FacetProps) {
  const [open, setOpen] = useState(true);
  const [expanded, setExpanded] = useState(false);
  const [search, setSearch] = useState('');
  const [searched, setSearched] = useState(false);
  const header = useRef<HTMLButtonElement>(null);
  const focusedRow = useRef<Element | null>(null);
  const id = useId();
  const name = facetLabels[facet];
  const ticked = new Set(selected.map(({ key }) => keyId(key)));
  const listed = [...(values?.values ?? [])].sort((a, b) => compareCounts(a.counts, b.counts, measure));
  const known = new Set(listed.map(({ key }) => keyId(key)));
  const rows: Row[] = [...listed, ...selected.filter(({ key }) => !known.has(keyId(key)))];
  const long = rows.length > TOP + 1;
  const text = search.trim().toLowerCase();
  const cut = long && !expanded && !text;
  const matches = ({ label }: UsageOption) => label.toLowerCase().includes(text);
  const shown = rows.filter((row, index) => ticked.has(keyId(row.key)) || (cut ? index < TOP : matches(row)));
  // The previous report does not know yet which subtasks a new selection covers.
  const covers = facet === 'task' && descendants && selected.length > 0 && !updating;

  // A row can leave the list at once, with the reply, or when the read fails. Its focus goes to the header.
  useLayoutEffect(() => {
    if (!focusedRow.current || focusedRow.current.isConnected) return;
    focusedRow.current = null;
    header.current?.focus();
  });

  function handleToggle({ key, label }: Row, checked: boolean) {
    // Unticking can put the row below the cut.
    if (!checked && cut) setExpanded(true);
    onToggle(facet, { key, label });
  }
  return (
    <section className={styles.facet}>
      <button ref={header} type="button" className={styles.facetHeader} aria-expanded={open} aria-controls={id}
        onClick={() => setOpen(!open)}>
        <span aria-hidden="true">{open ? '▾' : '▸'}</span> {name}
        {selected.length > 0 && <small>{selected.length} selected</small>}
      </button>
      <div id={id} hidden={!open}>
        {(long || searched) && <input type="search" className={form.input} placeholder="Find…"
          aria-label={`Find ${name.toLowerCase()}`} value={search} onFocus={() => setSearched(true)}
          onChange={(event) => setSearch(event.target.value)} />}
        <ul aria-label={name} onFocus={(event) => { focusedRow.current = event.target; }}
          onBlur={() => { focusedRow.current = null; }}>
          {shown.map((row) => {
            const { key, label, counts, included } = row;
            const checked = ticked.has(keyId(key));
            const covered = covers && !checked && included;
            const words = [label, values && (counts ? describeCounts(counts, measure) : 'no matches'),
              covered && 'included with its parent'].filter(Boolean).join(', ');
            return (
              <li key={keyId(key)}>
                <label className={styles.value} title={label}>
                  <input type="checkbox" checked={checked} disabled={!checked && !canAdd(selected, row)} aria-label={words}
                    onChange={(event) => handleToggle(row, event.target.checked)} />
                  <span className={styles.name}>{label}</span>
                  {covered && <small>via parent</small>}
                  {values && <span className={styles.valueCount} aria-hidden="true"><RowCount counts={counts} measure={measure} /></span>}
                </label>
              </li>
            );
          })}
        </ul>
        {text && !rows.some(matches) && <p>No match for “{search.trim()}”.</p>}
        {values && !rows.length && <p>Nothing recorded.</p>}
        {long && !text && <button type="button" className={form.quietButton} onClick={() => setExpanded(!expanded)}>
          {expanded ? 'Show fewer' : `Show all ${rows.length.toLocaleString()}`}
        </button>}
        {values && values.more > 0 && <p>
          Showing {values.values.length.toLocaleString()} of {(values.values.length + values.more).toLocaleString()}, largest
          first. Narrow the range to find others.
        </p>}
        {facet === 'task' && selected.some(({ key }) => key.length > 1)
          && <TaskScope descendants={descendants} onChange={onDescendantsChange} />}
      </div>
    </section>
  );
}

type RailProps = Pick<FacetProps, 'descendants' | 'measure' | 'updating' | 'onToggle' | 'onDescendantsChange'> & {
  facets?: UsageAnalytics['facets']; // From the last report, also while the next one loads.
  selected: Selection;
};
export function FacetRail({ facets, selected, measure, ...props }: RailProps) {
  return (
    <div className={styles.rail} role="group" aria-label="Filters">
      {facetNames.map((facet) => (
        // Tokens cannot tell the reporting statuses apart: all but one have none.
        <Facet key={facet} {...props} facet={facet} values={facets?.[facet]} selected={selected[facet]}
          measure={facet === 'status' ? 'observations' : measure} />
      ))}
    </div>
  );
}

type ChipsProps = {
  facets?: UsageAnalytics['facets']; // As for the rail. Its labels can be newer than those of the selection.
  selected: Selection;
  descendants: boolean;
  fallback: RefObject<HTMLElement | null>; // Takes the focus when no chip is left.
  onRemove: (facet: UsageFacet, option: UsageOption) => void;
  onClear: () => void;
};
export function FilterChips({ facets, selected, descendants, fallback, onRemove, onClear }: ChipsProps) {
  const chips = facetNames.flatMap((facet) => {
    const labels = new Map(facets?.[facet].values.map(({ key, label }) => [keyId(key), label]));
    return selected[facet].map((option) => ({ facet, option, label: labels.get(keyId(option.key)) ?? option.label }));
  });
  if (!chips.length) return null;

  function handleRemove(button: HTMLButtonElement, { facet, option }: (typeof chips)[number]) {
    const next = button.parentElement?.nextElementSibling;
    const target = next instanceof HTMLButtonElement ? next : next?.querySelector('button');
    (chips.length > 1 ? target : fallback.current)?.focus();
    onRemove(facet, option);
  }
  return (
    <div className={styles.chips} role="group" aria-label="Active filters">
      {chips.map((chip) => {
        const { facet, option, label } = chip;
        const scope = facet === 'task' && descendants && option.key.length > 1 ? ' + subtasks' : '';
        const text = `${facetLabels[facet]}: ${label}${scope}`;
        return (
          <span key={facet + keyId(option.key)} className={styles.chip}>
            <span className={styles.name} title={text}>{text}</span>
            <button type="button" className={form.removeButton} aria-label={`Remove filter ${text}`}
              onClick={(event) => handleRemove(event.currentTarget, chip)}>×</button>
          </span>
        );
      })}
      <button type="button" className={form.quietButton} onClick={() => {
        fallback.current?.focus();
        onClear();
      }}>Clear all</button>
    </div>
  );
}
