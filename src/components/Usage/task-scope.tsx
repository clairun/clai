import { useId } from 'react';

type ScopeProps = { variant?: 'header' | 'settings'; descendants: boolean; disabled?: boolean; onChange: (value: boolean) => void };
export function TaskScope({ descendants, disabled, onChange, variant }: ScopeProps) {
  const name = useId();
  return (
    <div role="radiogroup" aria-label="Task scope">
      <label><input type="radio" name={name} checked={!descendants} disabled={disabled} onChange={() => onChange(false)} /> {variant === 'header' ? 'Task' : 'This task only'}</label>
      <label><input type="radio" name={name} checked={descendants} disabled={disabled} onChange={() => onChange(true)} /> {variant === 'header' ? '+ Subtasks' : 'Including subtasks'}</label>
    </div>
  );
}
