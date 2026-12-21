import { useId } from 'react';

type ScopeProps = { descendants: boolean; onChange: (value: boolean) => void };
export function TaskScope({ descendants, onChange }: ScopeProps) {
  const name = useId();
  return (
    <div role="radiogroup" aria-label="Task scope">
      <label><input type="radio" name={name} checked={!descendants} onChange={() => onChange(false)} /> This task only</label>
      <label><input type="radio" name={name} checked={descendants} onChange={() => onChange(true)} /> Including subtasks</label>
    </div>
  );
}
