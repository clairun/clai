import { useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from 'react';
import type { UsageOption } from '../../assistant/usage';
import {
  cellOf, compactCount, measures, type ChartSeries, type Measure, type Part, type Slot, type TimeRange,
} from './analytics-model';
import { layoutChart, plot } from './time-chart-layout';
import { cellCount, countWords, gaps } from './usage-summary';
import styles from './analytics.module.css';

export const emptySlot = ({ future }: Slot) => (future ? 'Not yet' : 'Nothing recorded');

export function Swatch({ id, color }: { id: string; color: string }) {
  if (id === 'missing') return <span className={styles.hatch} />;
  return <span className={styles.swatch} style={{ background: color }} />;
}

const ownGaps = ({ counts }: Part) => (counts ? gaps(counts) : '');

export function PartCount({ part }: { part: Part }) {
  const own = ownGaps(part);
  return <>{cellCount(part)}{own && <small>{own}</small>}</>;
}

function slotWords(slot: Slot, series: ChartSeries[], measure: Measure) {
  if (!slot.counts) return `${slot.title}: ${emptySlot(slot)}`;
  const total = cellOf(slot.counts, measure);
  const parts = series.length < 2 ? [] : series.flatMap(({ label, cell }) => {
    const part = cell(slot);
    if (!part) return [];
    const own = ownGaps(part);
    return `${label} ${countWords(part)}${own && ` (${own})`}`;
  });
  const whole = total.value === null ? 'Total unknown' : countWords(total);
  return `${slot.title}: ${[whole, ...parts, gaps(slot.counts)].filter(Boolean).join(', ')}`;
}

type TipProps = { slot: Slot; series: ChartSeries[]; measure: Measure; color: (id: string) => string };
function Tip({ slot, series, measure, color }: TipProps) {
  const { counts } = slot;
  if (!counts) {
    return <><strong>{slot.title}</strong><p>{emptySlot(slot)}.{!slot.future && ' This is not a measured zero.'}</p></>;
  }
  const total = cellOf(counts, measure);
  return <>
    <strong>{slot.title}</strong>
    <p>{total.value === null ? 'Total unknown' : <>{measures[measure]} {cellCount(total)}</>}</p>
    {series.length > 1 && <dl>
      {series.map(({ id, label, cell }) => {
        const part = cell(slot);
        return part && <div key={id}>
          <dt><Swatch id={id} color={color(id)} />{label}</dt><dd><PartCount part={part} /></dd>
        </div>;
      })}
    </dl>}
    {counts.missing !== '0' && <p className={styles.tipGaps}>Without counts: {gaps(counts)}</p>}
  </>;
}

type PlotProps = {
  slots: Slot[];
  series: ChartSeries[];
  measure: Measure;
  label: string;
  highlighted?: string;
  color: (id: string) => string;
  onPick: (option: UsageOption) => void;
  onZoom?: (range: TimeRange) => void;
};
export function TimeChartPlot({ slots, series, measure, label, highlighted, color, onPick, onZoom }: PlotProps) {
  const container = useRef<HTMLDivElement>(null);
  const hatch = useId();
  const [width, setWidth] = useState(640);
  const [current, setCurrent] = useState(0);
  const [active, setActive] = useState<number>();
  useLayoutEffect(() => {
    if (!container.current || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(([entry]) => { if (entry) setWidth(entry.contentRect.width); });
    observer.observe(container.current);
    return () => observer.disconnect();
  }, []);

  const { bars, step, baseline, ticks, labelEvery } = layoutChart(slots, series, measure, width);
  const pickable = series.some(({ option }) => option);
  const last = slots.length - 1;
  const stop = Math.min(current, last);
  const lane = measure === 'observations' ? 0 : plot.lane;
  const shown = active === undefined ? undefined : slots[active];
  // Beside its bar, but never past the edge of the plot.
  const tipWidth = Math.min(250, width * 0.6);
  function tipLeft(index: number) {
    const left = plot.left + index * step;
    return Math.max(0, Math.min(index < slots.length / 2 ? left + step + 8 : left - 8 - tipWidth, width - tipWidth));
  }

  function handleKeyDown(event: KeyboardEvent<SVGGElement>, index: number) {
    const targets: Record<string, number> = { ArrowLeft: index - 1, ArrowRight: index + 1, Home: 0, End: last };
    const target = targets[event.key];
    if (target !== undefined) {
      const bar = event.currentTarget.parentElement?.children[target];
      if (bar instanceof SVGElement) bar.focus();
    } else if (event.key === 'Enter' || event.key === ' ') zoom(index);
    else return;
    event.preventDefault();
  }
  function zoom(index: number) {
    const slot = slots[index];
    if (slot?.counts) onZoom?.({ fromMs: slot.fromMs, toMs: slot.toMs });
  }

  return (
    <div className={styles.plot} ref={container}>
      <svg height={baseline + lane + plot.axis} role="group" aria-label={label}>
        <defs>
          <pattern id={hatch} width="4" height="4" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">
            <line x1="0" y1="0" x2="0" y2="4" className={styles.hatchLine} />
          </pattern>
        </defs>
        <g aria-hidden="true">
          {ticks.map(({ value, y }) => <g key={value}>
            <line x1={plot.left} x2={width - plot.right} y1={y} y2={y} className={value ? styles.grid : styles.axis} />
            <text x={plot.left - 8} y={y + 4} textAnchor="end">{compactCount(String(value))}</text>
          </g>)}
          {lane > 0 && <text x={plot.left - 8} y={baseline + 16} textAnchor="end">Gaps</text>}
          {slots.map((slot, index) => index % labelEvery === 0 && (
            <text key={slot.fromMs} x={plot.left + (index + 0.5) * step} y={baseline + lane + 16} textAnchor="middle">
              {slot.label}
            </text>
          ))}
        </g>
        <g>
          {bars.map(({ x, width: barWidth, top, segments, state, gaps: missing }, index) => {
            const slot = slots[index];
            if (!slot) return null;
            const left = plot.left + index * step;
            const middle = left + step / 2;
            const box = { x, width: barWidth, fill: `url(#${hatch})`, className: styles.gapBox };
            const laneText = missing && compactCount(missing);
            const clickable = slot.counts && (onZoom || pickable);
            return (
              <g key={slot.fromMs} role={onZoom && slot.counts ? 'button' : 'img'} className={styles.slot} data-state={state}
                aria-label={slotWords(slot, series, measure)} tabIndex={index === stop ? 0 : -1}
                onFocus={() => { setCurrent(index); setActive(index); }} onBlur={() => setActive(undefined)}
                onMouseMove={() => setActive(index)} onMouseLeave={() => setActive(undefined)}
                // A click that starts a read takes no focus. Returning it later would open the tooltip again.
                onMouseDown={(event) => { if (clickable) event.preventDefault(); }}
                // Only a move of the pointer shows the tooltip again, not the results coming back under it.
                onClickCapture={() => { if (clickable) setActive(undefined); }}
                onKeyDown={(event) => handleKeyDown(event, index)} onClick={() => zoom(index)}>
                <rect className={styles.column} x={left} y={plot.top - 20} width={step} height={plot.height + 20 + lane} />
                {segments.map(({ id, y, height }) => {
                  const option = series.find((item) => item.id === id)?.option;
                  return (
                    // A hairline between segments, left out where it would hide a small one.
                    <rect key={id} data-series={id} x={x} y={y} width={barWidth} height={height > 3 ? height - 1 : height}
                      fill={id === 'missing' ? `url(#${hatch})` : color(id)}
                      opacity={highlighted && highlighted !== id ? 0.2 : 1}
                      onClick={option && ((event) => { event.stopPropagation(); onPick(option); })} />
                  );
                })}
                {state === 'capped' && <>
                  <rect {...box} y={top - plot.cap} height={plot.cap} />
                  {step >= 12 && <text x={middle} y={top - plot.cap - 3} textAnchor="middle">+</text>}
                </>}
                {state === 'unknown' && <>
                  <rect {...box} y={baseline - plot.unknown} height={plot.unknown} />
                  {step >= 12 && <text x={middle} y={baseline - plot.unknown - 4} textAnchor="middle">?</text>}
                </>}
                {laneText && (step >= 8 * laneText.length + 4
                  ? <text x={middle} y={baseline + 16} textAnchor="middle">{laneText}</text>
                  : <rect {...box} y={baseline + 6} height={plot.lane - 10} />)}
              </g>
            );
          })}
        </g>
      </svg>
      {shown && active !== undefined && (
        <div className={styles.tip} aria-hidden="true" style={{ left: tipLeft(active), width: tipWidth }}>
          <Tip slot={shown} series={series} measure={measure} color={color} />
        </div>
      )}
    </div>
  );
}
