import React, { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom';
import { getMcpServers } from '../../api/client';
import { assistantClient } from '../../assistant';
import type { McpServerResponse, ProviderConnection } from '../../generated/bindings';
import ContextBadge from '../../components/ContextPanel/ContextBadge';
import McpServerAvatar from '../../components/ContextPanel/McpServerAvatar';
import McpServerSelector from '../../components/ContextPanel/McpServerSelector';
import ProviderSetupBadge from '../../components/ContextPanel/ProviderSetupBadge';
import { mcpConnectionIssue } from '../../utils/mcpConnectionIssue';
import { newWorkspaceDraft } from '../../fleet/newWorkspaceDraft';
import { getWorkspaceDetails, updateWorkspaceSessionMcp, setWorkspaceProvider } from '../client';
import styles from './WorkspaceContextBar.module.css';

const MCP_SERVERS_CHANGED_EVENT = 'mcp-servers-changed';
const CONNECTIONS_CHANGED_EVENT = 'assistant-provider-connections-changed';
// Dispatched by WorkspaceSettingsModal after a successful save so the
// self-loading bar refetches instead of persisting stale local state.
const WORKSPACE_SETTINGS_CHANGED_EVENT = 'workspace-settings-changed';
// Only header fields are read here (kind, MCP selection, provider), so the
// filesystem walk is skipped.
const DETAILS_OPTIONS = {
  includeFiles: false,
};

interface WorkspaceContextBarProps {
  /** `null`: the Fleet's new-workspace draft, applied when the workspace is created. */
  workspaceId: string | null;
}

// App-wide lists, kept across mounts: the bar remounts on every target
// switch, and must not vanish (and change height) while they reload.
let lastLists: { servers: McpServerResponse[]; connections: ProviderConnection[] } | null = null;

const draftDetails = () => ({
  kind: 'general',
  selectedMcpServerIds: newWorkspaceDraft.mcpServerIds,
  disabledMcpServerIds: newWorkspaceDraft.disabledMcpServerIds,
  providerConnectionIds: [newWorkspaceDraft.providerConnectionId],
});

/**
 * WorkspaceContextBar — shows MCP server badges and provider info for workspaces.
 *
 * Self-loading: only needs workspaceId, fetches its own data from the workspace details API.
 *
 * Agent workspaces: read-only display (MCP configured via agent settings in Fleet).
 * General workspace: editable — user can add/remove/toggle MCP servers.
 */
const WorkspaceContextBar = memo(({ workspaceId }: WorkspaceContextBarProps) => {
  const [showMcpSelector, setShowMcpSelector] = useState(false);
  const [availableMcpServers, setAvailableMcpServers] = useState(lastLists?.servers ?? []);
  const [providerConnections, setProviderConnections] = useState(lastLists?.connections ?? []);
  // Distinguishes "no providers configured" from "providers not loaded yet",
  // so the setup call-to-action doesn't flash on every startup.
  const [connectionsLoaded, setConnectionsLoaded] = useState(lastLists !== null);
  const [localMcpServerIds, setLocalMcpServerIds] = useState<string[]>([]);
  const [localDisabledIds, setLocalDisabledIds] = useState<string[]>([]);
  const [isAgent, setIsAgent] = useState(false);
  const [agentMcpServerIds, setAgentMcpServerIds] = useState<string[]>([]);
  const [selectedProviderId, setSelectedProviderId] = useState('');
  const [saveError, setSaveError] = useState<string | null>(null);
  // Controls stay disabled from a save until the reload after it lands, so
  // the next change is always computed from persisted state.
  const [saving, setSaving] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);

  // Load workspace details to determine type and MCP config
  useEffect(() => {
    let cancelled = false;

    const loadDetails = async () => {
      try {
        const details = workspaceId
          ? await getWorkspaceDetails(workspaceId, DETAILS_OPTIONS)
          : draftDetails();
        if (cancelled) return;
        const agent = details?.kind === 'agent';
        setIsAgent(agent);
        if (agent) {
          setAgentMcpServerIds(details?.selectedMcpServerIds || []);
        } else {
          // The Main's config is the only MCP store: selectedMcpServerIds is
          // the enabled set, disabledMcpServerIds the toggled-off remainder;
          // badges show the union.
          const enabled = details?.selectedMcpServerIds || [];
          const disabled = details?.disabledMcpServerIds || [];
          setLocalMcpServerIds([...enabled, ...disabled.filter((id) => !enabled.includes(id))]);
          setLocalDisabledIds(disabled);
        }
        // Reflect the workspace's actual provider. The backend lists it
        // preferred-first, so [0] is the connection interactive sends and
        // scheduled runs use.
        if (!agent) {
          setSelectedProviderId(details?.providerConnectionIds?.[0] || '');
        }
      } catch {
        // Details not available yet — fine
      } finally {
        if (!cancelled) setSaving(false);
      }
    };

    loadDetails();
    window.addEventListener(WORKSPACE_SETTINGS_CHANGED_EVENT, loadDetails);
    return () => {
      cancelled = true;
      window.removeEventListener(WORKSPACE_SETTINGS_CHANGED_EVENT, loadDetails);
    };
  }, [workspaceId, reloadKey]);

  // Load available MCP servers and provider connections
  useEffect(() => {
    let cancelled = false;

    let revision = 0;
    const load = async () => {
      const requestedAt = ++revision;
      try {
        const [servers, connections] = await Promise.all([
          getMcpServers(),
          assistantClient.listProviderConnections().catch(() => [] as ProviderConnection[]),
        ]);
        if (!cancelled && requestedAt === revision) {
          lastLists = { servers: servers || [], connections: connections || [] };
          setAvailableMcpServers(lastLists.servers);
          setProviderConnections(lastLists.connections);
          setConnectionsLoaded(true);
        }
      } catch {
        if (!cancelled && requestedAt === revision) {
          setAvailableMcpServers([]);
          setProviderConnections([]);
          setConnectionsLoaded(true);
        }
      }
    };

    load();
    window.addEventListener(MCP_SERVERS_CHANGED_EVENT, load);
    window.addEventListener(CONNECTIONS_CHANGED_EVENT, load);

    return () => {
      cancelled = true;
      window.removeEventListener(MCP_SERVERS_CHANGED_EVENT, load);
      window.removeEventListener(CONNECTIONS_CHANGED_EVENT, load);
    };
  }, []);

  const configuredMcpServers = useMemo(
    () => availableMcpServers.filter((s) => s.enabled),
    [availableMcpServers]
  );

  const displayMcpServerIds = isAgent ? agentMcpServerIds : localMcpServerIds;

  const displayMcpServers = useMemo(
    () => displayMcpServerIds
      .map((id) => availableMcpServers.find((s) => s.id === id))
      .filter((s): s is McpServerResponse => Boolean(s)),
    [displayMcpServerIds, availableMcpServers]
  );

  // Persists a change, then reloads so the bar shows what the backend kept.
  const save = useCallback(async (persist: () => Promise<unknown>) => {
    setSaving(true);
    setSaveError(null);
    try {
      await persist();
    } catch (err) {
      console.error('[WorkspaceContextBar] Failed to save:', err);
      // e.g. a workspace without a main agent has nowhere to store the selection.
      setSaveError(err instanceof Error ? err.message : String(err));
    }
    setReloadKey((key) => key + 1);
  }, []);

  const persistMcpChange = useCallback(
    // The backend receives the effective (enabled) list plus the disabled
    // remainder, so the toggle persists across restarts and disabled
    // servers are excluded from runs.
    (attachedIds: string[], disabledIds: string[]) => save(async () => {
      const enabledIds = attachedIds.filter((id) => !disabledIds.includes(id));
      if (workspaceId) return updateWorkspaceSessionMcp(workspaceId, enabledIds, disabledIds);
      newWorkspaceDraft.mcpServerIds = enabledIds;
      newWorkspaceDraft.disabledMcpServerIds = disabledIds;
    }),
    [workspaceId, save]
  );

  const handleAddMcp = useCallback(
    (serverId: string) => {
      if (isAgent || saving) return;
      const nextIds = localMcpServerIds.includes(serverId)
        ? localMcpServerIds
        : [...localMcpServerIds, serverId];
      persistMcpChange(nextIds, localDisabledIds);
    },
    [isAgent, saving, localMcpServerIds, localDisabledIds, persistMcpChange]
  );

  const handleRemoveMcp = useCallback(
    (serverId: string) => {
      if (isAgent || saving) return;
      persistMcpChange(
        localMcpServerIds.filter((id) => id !== serverId),
        localDisabledIds.filter((id) => id !== serverId)
      );
    },
    [isAgent, saving, localMcpServerIds, localDisabledIds, persistMcpChange]
  );

  const handleToggleMcp = useCallback(
    (serverId: string) => {
      if (isAgent || saving) return;
      const isDisabled = localDisabledIds.includes(serverId);
      const nextDisabled = isDisabled
        ? localDisabledIds.filter((id) => id !== serverId)
        : [...localDisabledIds, serverId];
      persistMcpChange(localMcpServerIds, nextDisabled);
    },
    [isAgent, saving, localMcpServerIds, localDisabledIds, persistMcpChange]
  );

  const enabledProviders = useMemo(
    () => providerConnections.filter((c) => c.enabled),
    [providerConnections]
  );

  const handleProviderChange = useCallback(
    (e: React.ChangeEvent<HTMLSelectElement>) => {
      const id = e.target.value;
      setSelectedProviderId(id);
      save(async () => {
        if (workspaceId) return setWorkspaceProvider(workspaceId, id);
        newWorkspaceDraft.providerConnectionId = id;
      });
    },
    [workspaceId, save]
  );

  const hasConfiguredServers = configuredMcpServers.length > 0;
  const hasProviders = !isAgent && enabledProviders.length > 0;
  // First-run state: nothing to select. Show the setup call-to-action where
  // the picker would be, so a fresh install has an obvious next step.
  const needsProvider = !isAgent && connectionsLoaded && enabledProviders.length === 0;
  const hasBadges =
    displayMcpServers.length > 0 || (!isAgent && hasConfiguredServers) || hasProviders || needsProvider;

  // The bar scrolls horizontally with a hidden scrollbar (WebKitGTK draws
  // its overlay bar over the badges), so provide the affordances here:
  // a vertical wheel scrolls the row (native non-passive listener —
  // React's delegated wheel handlers are passive, so preventDefault would
  // be ignored and the page would scroll instead), and edge fades appear
  // on whichever side has clipped badges.
  const barRef = useRef<HTMLDivElement | null>(null);
  const [fadeLeft, setFadeLeft] = useState(false);
  const [fadeRight, setFadeRight] = useState(false);
  useEffect(() => {
    const el = barRef.current;
    if (!el) return undefined;

    const update = () => {
      setFadeLeft(el.scrollLeft > 1);
      setFadeRight(el.scrollLeft + el.clientWidth < el.scrollWidth - 1);
    };
    const onWheel = (event: WheelEvent) => {
      if (event.deltaX !== 0) return; // native horizontal gesture works as-is
      if (el.scrollWidth <= el.clientWidth) return;
      el.scrollLeft += event.deltaY;
      event.preventDefault();
    };

    update();
    el.addEventListener('wheel', onWheel, { passive: false });
    el.addEventListener('scroll', update, { passive: true });
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(update);
    observer?.observe(el);
    return () => {
      el.removeEventListener('wheel', onWheel);
      el.removeEventListener('scroll', update);
      observer?.disconnect();
    };
    // Re-evaluate the fades when the badge set changes — content growth
    // doesn't resize the bar itself, so the ResizeObserver misses it.
  }, [hasBadges, displayMcpServers.length, enabledProviders.length]);

  if (!hasBadges) return null;

  return (
    <>
      <div
        ref={barRef}
        className={`${styles.contextBar} ${fadeLeft ? styles.fadeLeft : ''} ${fadeRight ? styles.fadeRight : ''}`}
      >
        {hasProviders && (
          <label className={styles.providerPicker}>
            <svg className={styles.providerIcon} width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
              <path d="M12 2L2 7l10 5 10-5-10-5z" />
              <path d="M2 17l10 5 10-5" />
              <path d="M2 12l10 5 10-5" />
            </svg>
            <select
              className={styles.providerSelect}
              value={selectedProviderId || enabledProviders[0]?.id}
              disabled={saving}
              onChange={handleProviderChange}
            >
              {enabledProviders.map((conn) => (
                <option key={conn.id} value={conn.id}>
                  {conn.modelId ? `${conn.name} — ${conn.modelId}` : conn.name}
                </option>
              ))}
            </select>
            <svg className={styles.providerChevron} width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <polyline points="6 9 12 15 18 9" />
            </svg>
          </label>
        )}

        {needsProvider && <ProviderSetupBadge />}

        {displayMcpServers.map((server) => {
          const isDisabled = localDisabledIds.includes(server.id);
          const issue = isDisabled ? null : mcpConnectionIssue(server);
          const badgeText = issue ? `${issue} · ${server.name}` : server.name;
          return (
            <ContextBadge
              key={server.id}
              type="mcp"
              label={server.name}
              value={badgeText}
              variant={isDisabled ? 'disabled' : undefined}
              iconElement={<McpServerAvatar server={server} disabled={isDisabled} />}
              onClick={isAgent ? undefined : () => handleToggleMcp(server.id)}
              clickable={!isAgent}
              titleOverride={
                isAgent
                  ? `${badgeText}: configured in agent settings`
                  : `${badgeText}: click to ${isDisabled ? 'enable' : 'disable'}`
              }
            />
          );
        })}

        {!isAgent && hasConfiguredServers && (
          <ContextBadge
            type="mcp"
            label="Add MCP"
            value="Add MCP"
            variant="add"
            onClick={() => setShowMcpSelector(true)}
            clickable={true}
          />
        )}

        {saveError && (
          <span className={styles.saveError} role="alert">
            {saveError}
          </span>
        )}
      </div>

      {showMcpSelector && ReactDOM.createPortal(
        <McpServerSelector
          servers={configuredMcpServers}
          attachedIds={localMcpServerIds}
          disabledIds={localDisabledIds}
          onAdd={handleAddMcp}
          onRemove={handleRemoveMcp}
          onClose={() => setShowMcpSelector(false)}
        />,
        document.body
      )}
    </>
  );
});

WorkspaceContextBar.displayName = 'WorkspaceContextBar';

export default WorkspaceContextBar;
