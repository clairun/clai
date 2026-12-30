import { useEffect, useMemo, useState } from 'react';
import AgentAvatar from '../Agents/AgentAvatar';
import { mainIdentity } from '../Agents/agentIdentity';
import WorkspaceSearch, { type WorkspaceSearchEntry } from '../WorkspaceSearch';
import { useFleetStore } from '../../fleet/fleetStore';
import { listWorkspaces } from '../../workspace/client';
import type { WorkspaceListEntry } from '../../generated/bindings';
import { formatCount } from '../../utils/formatCount';
import { formatRelativeTime } from '../../utils/taskDisplay';
import styles from './TerminalEmulator.module.css';

export const PICKER_SHORTCUT = 'Ctrl/Cmd+K';

/**
 * Searchable list of every workspace, for the Fleet terminal's target:
 * the Fleet's first, then the rest by recency. Picking one selects it,
 * which puts it on the stage however old it is. The first option selects
 * none, so the next prompt creates a workspace.
 */
const WorkspacePicker = ({ onClose }: { onClose: () => void }) => {
  const cards = useFleetStore((s) => s.fleet.cards);
  const [all, setAll] = useState<WorkspaceListEntry[]>([]);

  useEffect(() => {
    let cancelled = false;
    listWorkspaces()
      .then((list) => !cancelled && setAll(list))
      .catch(() => {
        // The Fleet's own workspaces still show.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const entries = useMemo((): WorkspaceSearchEntry[] => {
    const onFleet = Object.values(cards)
      .sort((a, b) => b.lastActivityAt - a.lastActivityAt)
      .map((card) => ({
        id: card.workspaceId,
        title: card.title || 'Workspace',
        detail: `On the Fleet · ${formatRelativeTime(card.lastActivityAt)}`,
        icon: <AgentAvatar identity={mainIdentity(card.main)} size={20} ring={false} label="Main" />,
      }));
    const rest = all
      .filter((w) => !cards[w.id])
      .sort((a, b) => Number(b.updatedAt) - Number(a.updatedAt))
      .map((w) => ({
        id: w.id,
        title: w.title || 'Workspace',
        detail: `${formatCount(Number(w.messageCount))} messages · ${formatRelativeTime(w.updatedAt)}`,
        // Only the Fleet's workspaces know their Main.
        icon: <AgentAvatar identity={mainIdentity()} size={20} ring={false} label="Main" />,
      }));
    return [...onFleet, ...rest];
  }, [cards, all]);

  const pick = (entry: WorkspaceSearchEntry | null) => {
    const { fleet, select, loadSnapshot } = useFleetStore.getState();
    select(entry?.id ?? null);
    // Not among the loaded cards: the snapshot keeps the selected one.
    if (entry && !fleet.cards[entry.id]) void loadSnapshot();
    onClose();
  };

  return (
    <div className={styles.picker} role="dialog" aria-label="Choose the target workspace">
      <WorkspaceSearch
        entries={entries}
        placeholder={`Search workspaces (${PICKER_SHORTCUT})`}
        pinned={
          <>
            <span className={styles.createIcon} aria-hidden="true">+</span>
            <span className={styles.createTitle}>Create workspace</span>
          </>
        }
        onPick={pick}
        onClose={onClose}
      />
    </div>
  );
};

export default WorkspacePicker;
