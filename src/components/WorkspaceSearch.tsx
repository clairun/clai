import { useEffect, useRef, useState } from 'react';
import type React from 'react';
import styles from './WorkspaceSearch.module.css';

export interface WorkspaceSearchEntry {
  id: string;
  title: string;
  detail: string;
  icon?: React.ReactNode;
}

interface WorkspaceSearchProps {
  /** In the order to list them; typing filters them by title. */
  entries: WorkspaceSearchEntry[];
  placeholder: string;
  /** An option above the entries that no search filters out; picking it passes null. */
  pinned?: React.ReactNode;
  /** Shown when nothing is left to pick. */
  emptyText?: string;
  /** Id of a text about what picking does, read with the field. */
  describedBy?: string;
  onPick: (entry: WorkspaceSearchEntry | null) => void;
  /** Esc, or focus gone elsewhere. */
  onClose: () => void;
}

const PINNED = 'pinned';
const keyOf = (entry: WorkspaceSearchEntry | null): string => entry?.id ?? PINNED;

/**
 * A search field over a list of workspaces, keyboard first: the field has
 * focus, typing highlights the first match, Enter picks the highlighted
 * option, Esc closes. Without a pinned option nothing is highlighted until
 * the user types or uses the arrows, so a stray Enter picks nothing. The
 * highlight belongs to a workspace, not to a row: when the list changes it
 * moves with it, or goes if the workspace is gone.
 */
const WorkspaceSearch = ({
  entries,
  placeholder,
  pinned,
  emptyText,
  describedBy,
  onPick,
  onClose,
}: WorkspaceSearchProps) => {
  const [query, setQuery] = useState('');
  const [active, setActive] = useState<string | null>(null);
  const listRef = useRef<HTMLUListElement | null>(null);

  const needle = query.trim().toLowerCase();
  const matches = needle ? entries.filter((e) => e.title.toLowerCase().includes(needle)) : entries;
  const options: (WorkspaceSearchEntry | null)[] = pinned ? [null, ...matches] : matches;
  if (active === null && needle && matches[0]) setActive(matches[0].id);
  const at = options.findIndex((option) => keyOf(option) === active);
  const highlighted = at < 0 && pinned ? 0 : at;
  // The list can open under a resting pointer, which must not arm Enter.
  const pointerHighlights = !!pinned || !!needle;

  useEffect(() => {
    listRef.current?.querySelector('[aria-selected="true"]')?.scrollIntoView?.({ block: 'nearest' });
  }, [highlighted]);

  const onKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (options.length === 0) return;
      const next = e.key === 'ArrowDown' ? highlighted + 1 : Math.max(highlighted, 0) - 1;
      setActive(keyOf(options[(next + options.length) % options.length] ?? null));
    } else if (e.key === 'Enter' && !e.nativeEvent.isComposing) {
      e.preventDefault();
      const picked = options[highlighted];
      if (picked !== undefined) onPick(picked);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onClose();
    }
  };

  const optionId = (index: number) => `workspace-search-option-${index}`;
  return (
    <>
      <input
        autoFocus
        className={styles.search}
        role="combobox"
        aria-expanded="true"
        aria-controls="workspace-search-list"
        aria-activedescendant={highlighted >= 0 ? optionId(highlighted) : undefined}
        aria-label="Search workspaces"
        aria-describedby={describedBy}
        placeholder={placeholder}
        value={query}
        onChange={(e) => {
          setQuery(e.target.value);
          setActive(null);
        }}
        onKeyDown={onKeyDown}
        onBlur={onClose}
        spellCheck={false}
        autoComplete="off"
      />
      <ul ref={listRef} id="workspace-search-list" className={styles.list} role="listbox" aria-label="Workspaces">
        {options.map((entry, index) => (
          <li
            key={keyOf(entry)}
            id={optionId(index)}
            role="option"
            aria-selected={index === highlighted}
            className={pointerHighlights ? styles.option : `${styles.option} ${styles.unarmed}`}
            // Keep focus in the search, so a click doesn't close it first.
            onMouseDown={(e) => e.preventDefault()}
            // Not on enter: rows also move under a resting pointer.
            onMouseMove={pointerHighlights ? () => setActive(keyOf(entry)) : undefined}
            onClick={() => onPick(entry)}
          >
            {entry ? (
              <>
                {entry.icon}
                <span className={styles.title}>{entry.title}</span>
                <span className={styles.detail}>{entry.detail}</span>
              </>
            ) : (
              pinned
            )}
          </li>
        ))}
      </ul>
      {options.length === 0 && emptyText && <p className={styles.empty} role="status">{emptyText}</p>}
    </>
  );
};

export default WorkspaceSearch;
