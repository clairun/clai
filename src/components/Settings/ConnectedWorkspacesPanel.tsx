import { useEffect, useRef, useState } from 'react';
import {
  setRefusesWorkspaceWork,
  setWorkspacesConnected,
} from '../../workspace/client';
import type { WorkspaceListEntry } from '../../generated/bindings';
import type { WorkspaceList } from '../../layouts/FleetLayout';
import { errText } from '../../fleet/workspaceStatus';
import { askOnce } from '../../utils/askOnce';
import { formatCount } from '../../utils/formatCount';
import { formatRelativeTime } from '../../utils/taskDisplay';
import WorkspaceSearch from '../WorkspaceSearch';
import { Switch } from './ListEditors';
import form from './SettingsForm.module.css';
import styles from './ConnectedWorkspacesPanel.module.css';

const titleOf = (workspace: WorkspaceListEntry): string => workspace.title || 'Workspace';

/**
 * Which workspaces this one may exchange work with. Every control acts at
 * once, and what shows is always the saved state: the shared list, read again
 * after each change, whether it worked or not.
 */
const ConnectedWorkspacesPanel = ({ workspaceId, title, workspaceList }: {
  workspaceId: string;
  title: string;
  workspaceList: WorkspaceList;
}) => {
  const { workspaces, workspacesError, loadWorkspaces } = workspaceList;
  const [error, setError] = useState<string | null>(null);
  const [changing, setChanging] = useState(false);
  const [searching, setSearching] = useState(false);
  const connectButton = useRef<HTMLButtonElement>(null);
  const search = useRef<HTMLDivElement>(null);
  // Nor reopen by itself, taking the focus, once the list can be read again.
  if (workspacesError && searching) setSearching(false);

  // One at a time: until the saved state is read again, the controls are inert
  // but keep the focus, which disabling them would drop.
  const change = async (write: () => Promise<void>) => {
    if (changing) return;
    setChanging(true);
    let problem: string | null = null;
    try {
      await write();
    } catch (err) {
      problem = errText(err, 'Failed to save the change.');
    }
    await loadWorkspaces();
    setError(problem);
    setChanging(false);
  };

  // In a small window its results would open out of sight.
  useEffect(() => {
    if (searching) search.current?.scrollIntoView?.({ block: 'nearest' });
  }, [searching]);

  const own = workspacesError ? undefined : workspaces.find((w) => w.id === workspaceId);
  const others = workspaces.filter((w) => w.id !== workspaceId);
  // Two workspaces are connected while each lists the other.
  const isConnected = (other: WorkspaceListEntry) =>
    !!own?.connectedWorkspaceIds.includes(other.id) && other.connectedWorkspaceIds.includes(workspaceId);
  const connected = others.filter(isConnected).sort((a, b) => titleOf(a).localeCompare(titleOf(b)));

  // Tells workspaces of the same name apart; empty when the name is enough.
  const shortId = (workspace: WorkspaceListEntry) =>
    workspaces.some((w) => w.id !== workspace.id && titleOf(w) === titleOf(workspace)) ? workspace.id.slice(0, 8) : '';
  const nameOf = (workspace: WorkspaceListEntry) => [titleOf(workspace), shortId(workspace)].filter(Boolean).join(' ');

  const closeSearch = () => {
    // Esc or a choice leaves focus in the search; a click elsewhere took it.
    if (search.current?.contains(document.activeElement)) connectButton.current?.focus();
    setSearching(false);
  };

  const disconnect = (other: WorkspaceListEntry) => change(async () => {
    const name = nameOf(other);
    const confirmed = await askOnce(
      `${name} and ${title} will no longer be able to ask each other for work. Work in progress continues, but its answer is not delivered unless you reconnect them before it ends.`,
      { title: `Disconnect ${name}?`, kind: 'warning', okLabel: 'Disconnect', cancelLabel: 'Cancel' }
    );
    if (!confirmed) return;
    // The button that has focus goes away with its row.
    connectButton.current?.focus();
    await setWorkspacesConnected(workspaceId, other.id, false);
  });

  return (
    <section className={`${form.panel} ${styles.panel}`} aria-labelledby="connected-workspaces-title" aria-busy={changing}>
      <header className={form.panelHeader}>
        <h3 id="connected-workspaces-title" className={form.panelTitle}>Connected workspaces</h3>
        <span className={form.panelMeta}>Changes apply at once</span>
      </header>
      <div className={`${form.panelBody} ${styles.body}`}>
        <p className={form.lede}>
          Connected workspaces can ask each other&apos;s main agent for work. Requests start without asking you and
          run with the receiving workspace&apos;s own agents, models and permissions, so they can use anything it can
          reach.
        </p>
        {error && <p className={form.errorBanner} role="alert">{error}</p>}
        {workspacesError && <p className={form.errorBanner} role="alert">{workspacesError}</p>}
        {own && (
          <>
            <Switch
              label="Accept work from other workspaces"
              hint={own.refusesWorkspaceWork
                ? 'New requests are refused, not stored. Work already accepted continues.'
                : 'Turn off to refuse new requests for a while. The connections stay.'}
              checked={!own.refusesWorkspaceWork}
              onChange={(accepts) => change(() => setRefusesWorkspaceWork(workspaceId, !accepts))}
            />

            <div className={styles.listHeader}>
              <span id="connected-with" className={form.label}>Connected with</span>
              <button
                ref={connectButton}
                type="button"
                className={form.secondaryButton}
                aria-expanded={searching}
                // Or the search would lose focus and close, and the click reopen it.
                onMouseDown={(e) => { if (searching) e.preventDefault(); }}
                onClick={() => (searching ? closeSearch() : setSearching(!changing))}
              >
                Connect workspace
              </button>
            </div>

            {searching && (
              <div
                ref={search}
                className={styles.search}
                // A click on the sentence or the padding is not a click outside.
                onMouseDown={(e) => { if (!(e.target instanceof HTMLInputElement)) e.preventDefault(); }}
              >
                <p id="connect-both-ways" className={form.lede}>
                  Choosing one connects both ways: either workspace can then start work in the other.
                </p>
                <WorkspaceSearch
                  // The list arrives most recent first.
                  entries={others.filter((other) => !isConnected(other)).map((other) => ({
                    id: other.id,
                    title: titleOf(other),
                    detail: [shortId(other), `${formatCount(Number(other.messageCount))} messages`, formatRelativeTime(other.updatedAt)]
                      .filter(Boolean).join(' · '),
                  }))}
                  placeholder="Search workspaces"
                  emptyText="No workspaces to connect."
                  describedBy="connect-both-ways"
                  onPick={(other) => {
                    closeSearch();
                    if (other) void change(() => setWorkspacesConnected(workspaceId, other.id, true));
                  }}
                  onClose={closeSearch}
                />
              </div>
            )}

            {connected.length === 0 ? (
              <p className={form.listEmpty}>Not connected to any workspace.</p>
            ) : (
              <ul className={form.list} aria-labelledby="connected-with">
                {connected.map((other) => (
                  <li key={other.id} className={form.listItem}>
                    <span className={styles.name} title={titleOf(other)}>{titleOf(other)}</span>
                    {shortId(other) && <span className={form.panelMeta}>{shortId(other)}</span>}
                    <button
                      type="button"
                      className={form.quietButton}
                      aria-label={`Disconnect ${nameOf(other)}`}
                      onClick={() => disconnect(other)}
                    >
                      Disconnect
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </>
        )}
      </div>
    </section>
  );
};

export default ConnectedWorkspacesPanel;
