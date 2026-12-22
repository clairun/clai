import { useId } from 'react';

type ScopeProps = { variant?: 'header' | 'settings'; descendants: boolean; onChange: (value: boolean) => void };
export function TaskScope({ descendants, onChange, variant }: ScopeProps) {
  const name = useId();
  return (
    <div role="radiogroup" aria-label="Task scope">
      <label><input type="radio" name={name} checked={!descendants} onChange={() => onChange(false)} /> {variant === 'header' ? 'Task' : 'This task only'}</label>
      <label><input type="radio" name={name} checked={descendants} onChange={() => onChange(true)} /> {variant === 'header' ? '+ Subtasks' : 'Including subtasks'}</label>
    </div>
  );
}
