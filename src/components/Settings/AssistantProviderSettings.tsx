import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom';
import { assistantClient } from '../../assistant';
import type {
  AuthMode,
  ModelInfo,
  ProviderCatalogEntry,
  ProviderConnection,
  ProviderDescriptor,
} from '../../generated/bindings';
import styles from './ProviderSettings.module.css';
// The add/edit form opens in a portal modal over the settings modal —
// same pattern (and stylesheet) as the MCP server form, so the two item
// editors look and behave identically.
import modalStyles from './McpServerFormModal.module.css';
import { openExternal } from '../../utils/openExternal';
import { useOverlayLayer } from '../../hooks/useOverlayLayer';
import { EnvVarEditor, envRowsError, rowsFromEntries, rowsToEnvVars, type EnvRow } from './EnvVarEditor';

import { askOnce } from '../../utils/askOnce';
import { notifySettingsChanged } from '../../utils/settingsEvents';

const CONNECTIONS_CHANGED_EVENT = 'assistant-provider-connections-changed';
const CREDENTIAL_CLEANUP_MESSAGE = 'CLAI still needs to check the OS keyring and remove any old credentials. Start or unlock your keyring, then reopen Provider Settings.';

const credentialStoreFailure = (error: unknown): 'unavailable' | 'locked' | null => {
  const message = typeof error === 'string' ? error : error instanceof Error ? error.message : '';
  if (message.startsWith('CREDENTIAL_STORE_UNAVAILABLE:')) return 'unavailable';
  if (message.startsWith('CREDENTIAL_STORE_LOCKED:')) return 'locked';
  return null;
};

const credentialStoreMessage = (error: unknown, failure: 'unavailable' | 'locked'): string => {
  const message = typeof error === 'string' ? error : error instanceof Error ? error.message : '';
  const detail = message.slice(message.indexOf(':') + 1).trim();
  if (detail) return detail;
  return failure === 'locked'
    ? 'Unlock your OS keyring, then save again.'
    : 'Start or install a Secret Service keyring, then save again.';
};

const isLinux = () => document.documentElement.getAttribute('data-platform') === 'linux';

interface ConnectionForm {
  id: string | null;
  name: string;
  /** Wire/execution protocol adapter key. */
  protocolId: string;
  /** Brand/catalog id (drives logo + preset). */
  providerId: string;
  apiKey: string;
  baseUrl: string;
  modelId: string;
  enabled: boolean;
  authMode: AuthMode | null;
  /** Env vars for a CLI connection's process; unused for API connections. */
  envRows: EnvRow[];
}

const LoadingIcon = () => (
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" className={styles.spinner}>
    <circle cx="12" cy="12" r="10" opacity="0.25" />
    <path d="M12 2a10 10 0 0 1 10 10" />
  </svg>
);

const CheckIcon = () => (
  <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
    <polyline points="20 6 9 17 4 12" />
  </svg>
);

const CloseIcon = () => (
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
    <line x1="18" y1="6" x2="6" y2="18" />
    <line x1="6" y1="6" x2="18" y2="18" />
  </svg>
);

const secondaryButtonStyle: React.CSSProperties = {
  appearance: 'none',
  border: '1px solid var(--color-border-medium)',
  background: 'var(--color-bg-elevated)',
  color: 'var(--color-text-secondary)',
  borderRadius: '8px',
  padding: '6px 10px',
  fontSize: '12px',
  fontWeight: 600,
  cursor: 'pointer',
};

const initialForm: ConnectionForm = {
  id: null,
  name: '',
  protocolId: 'openai',
  providerId: 'openai',
  apiKey: '',
  baseUrl: '',
  modelId: '',
  enabled: true,
  authMode: null,
  envRows: [],
};

const CLI_BINARY_PLACEHOLDERS: Record<string, string> = {
  'claude-code': 'claude',
  codex: 'codex',
  opencode: 'opencode',
};

const OFFICIAL_PROVIDER_BASE_URLS: Record<string, string> = {
  openai: 'https://api.openai.com/v1',
  anthropic: 'https://api.anthropic.com',
};

// The Anthropic adapter appends /v1 itself.
const CUSTOM_BASE_URL_EXAMPLES: Record<string, string> = {
  openai: 'https://llm.example.com/v1',
  anthropic: 'https://llm.example.com',
};

const DARK_THEME_LOGOS = new Set(['anthropic', 'codex', 'opencode', 'ollama', 'lmstudio']);

const normalizeBaseUrl = (value?: string | null): string =>
  (value || '').trim().replace(/\/+$/, '').toLowerCase();

const customProviderIdForProtocol = (protocolId: string): string | null => {
  if (protocolId === 'openai') return 'custom-openai';
  if (protocolId === 'anthropic') return 'custom-anthropic';
  return null;
};

const isCustomEndpointForProtocolBrand = (
  protocolId: string,
  providerId: string,
  baseUrl?: string | null,
): boolean => {
  if (providerId !== protocolId) return false;
  const officialBaseUrl = OFFICIAL_PROVIDER_BASE_URLS[protocolId];
  if (!officialBaseUrl) return false;
  const currentBaseUrl = normalizeBaseUrl(baseUrl);
  return currentBaseUrl.length > 0 && currentBaseUrl !== normalizeBaseUrl(officialBaseUrl);
};

const catalogProviderIdForEndpoint = (
  connection: ProviderConnection,
  catalog: ProviderCatalogEntry[],
): string | null => {
  const currentBaseUrl = normalizeBaseUrl(connection.baseUrl);
  if (!currentBaseUrl) return null;
  return catalog.find((entry) =>
    entry.protocolId === connection.protocolId
    && normalizeBaseUrl(entry.defaultBaseUrl) === currentBaseUrl
  )?.id || null;
};

const displayProviderIdForConnection = (
  connection: ProviderConnection,
  catalog: ProviderCatalogEntry[] = [],
): string => {
  const providerId = connection.providerId || connection.protocolId;
  if (providerId === connection.protocolId) {
    const catalogMatch = catalogProviderIdForEndpoint(connection, catalog);
    if (catalogMatch) return catalogMatch;
  }
  if (isCustomEndpointForProtocolBrand(connection.protocolId, providerId, connection.baseUrl)) {
    return customProviderIdForProtocol(connection.protocolId) || providerId;
  }
  return providerId;
};

const catalogEntryForConnection = (
  connection: ProviderConnection,
  catalog: ProviderCatalogEntry[],
): ProviderCatalogEntry | null => {
  const displayProviderId = displayProviderIdForConnection(connection, catalog);
  return catalog.find((entry) => entry.id === displayProviderId)
    || catalog.find((entry) => entry.id === connection.providerId)
    || null;
};

/** The endpoint the backend uses when a connection stores no base URL. */
const defaultBaseUrlFor = (entry: ProviderCatalogEntry | null, protocolId: string): string =>
  entry?.defaultBaseUrl || OFFICIAL_PROVIDER_BASE_URLS[protocolId] || '';

const apiKeyPlaceholder = (editing: boolean, secretHint: string | null): string => {
  if (editing && secretHint) return `\u2022\u2022\u2022\u2022${secretHint} \u2014 leave blank to keep`;
  return editing ? 'Leave blank to keep existing key' : 'sk-...';
};

const useAppTheme = (): 'light' | 'dark' => {
  const getTheme = () =>
    document.documentElement.getAttribute('data-theme') === 'dark' ? 'dark' : 'light';
  const [theme, setTheme] = useState<'light' | 'dark'>(getTheme);

  useEffect(() => {
    const observer = new MutationObserver(() => setTheme(getTheme()));
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ['data-theme'],
    });
    return () => observer.disconnect();
  }, []);

  return theme;
};

/** Brand logo with a monogram fallback so a missing SVG never breaks the UI. */
const ProviderLogo = ({ providerId, size = 28 }: { providerId: string; size?: number }) => {
  const theme = useAppTheme();
  const [failedSrc, setFailedSrc] = useState<string | null>(null);
  const normalizedProviderId = (providerId || '').trim();
  const themedProviderId = theme === 'dark' && DARK_THEME_LOGOS.has(normalizedProviderId)
    ? `${normalizedProviderId}-dark`
    : normalizedProviderId;
  const imageSrc = themedProviderId ? `/provider-catalog/${themedProviderId}.svg` : '';
  const letter = (normalizedProviderId || '?').charAt(0).toUpperCase() || '?';
  const box: React.CSSProperties = {
    width: size,
    height: size,
    flexShrink: 0,
    borderRadius: '6px',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    objectFit: 'contain',
  };

  if (failedSrc === imageSrc || !normalizedProviderId) {
    return (
      <div
        style={{
          ...box,
          background: 'var(--color-bg-elevated)',
          border: '1px solid var(--color-border-light)',
          color: 'var(--color-text-secondary)',
          fontSize: size * 0.5,
          fontWeight: 700,
        }}
        aria-hidden="true"
      >
        {letter}
      </div>
    );
  }
  return (
    <img
      src={imageSrc}
      alt=""
      style={box}
      onError={() => setFailedSrc(imageSrc)}
    />
  );
};

interface AssistantProviderSettingsProps {
  // 'new' opens the "Add Connection" flow immediately — used by first-run
  // deep links (e.g. the "Configure a provider first" badge in the chat).
  initialAction?: 'new' | null;
}

const AssistantProviderSettings = ({ initialAction = null }: AssistantProviderSettingsProps) => {
  const [connections, setConnections] = useState<ProviderConnection[]>([]);
  // Last-4 API-key hint (••••1234) for the connection currently being
  // edited. Fetched LAZILY on edit-open (one keyring read), never for the
  // whole list.
  const [editSecretHint, setEditSecretHint] = useState<string | null>(null);
  const [adapters, setAdapters] = useState<ProviderDescriptor[]>([]);
  const [catalog, setCatalog] = useState<ProviderCatalogEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [testingId, setTestingId] = useState<string | null>(null);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [formOpen, setFormOpen] = useState(false);
  const [form, setForm] = useState<ConnectionForm>(initialForm);
  // The catalog entry backing the current form (null for CLI picks and for
  // editing a legacy/custom connection with no matching entry).
  const [selectedEntry, setSelectedEntry] = useState<ProviderCatalogEntry | null>(null);
  const [showAdvancedUrl, setShowAdvancedUrl] = useState(false);
  const [probeModels, setProbeModels] = useState<ModelInfo[]>([]);
  const [probing, setProbing] = useState(false);
  // Page-level error (load/test/delete) vs. form-level error (validation,
  // save) — the latter renders inside the form modal where the user is.
  const [error, setError] = useState<string | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [storageFailure, setStorageFailure] = useState<'unavailable' | 'locked' | null>(null);
  const [success, setSuccess] = useState<string | null>(null);
  const [pendingCleanupCount, setPendingCleanupCount] = useState(0);
  const [descriptorModels, setDescriptorModels] = useState<ModelInfo[]>([]);

  const selectedAdapter = useMemo(
    () => adapters.find((adapter) => adapter.id === form.protocolId) || null,
    [adapters, form.protocolId],
  );
  const isCliAdapter = selectedAdapter?.isCliBacked === true;
  const requiresKey = selectedEntry ? selectedEntry.requiresApiKey : true;
  const baseUrlLocked = selectedEntry?.baseUrlLocked === true;
  // Without a URL a custom entry sends its key to the official API; legacy URL-less connections stay exempt.
  const editingConnection = connections.find((connection) => connection.id === editingId);
  const isCustomEntry = !isCliAdapter && selectedEntry !== null && !selectedEntry.defaultBaseUrl;
  const savedWithoutBaseUrl = Boolean(editingConnection) && !editingConnection?.baseUrl;
  const baseUrlRequired = isCustomEntry && !savedWithoutBaseUrl;
  const showOfficialApiWarning = isCustomEntry && savedWithoutBaseUrl && !form.baseUrl.trim();
  const baseUrlMissing = baseUrlRequired && !form.baseUrl.trim();

  const cliAdapters = useMemo(
    () => adapters.filter((adapter) => adapter.isCliBacked),
    [adapters],
  );
  const hostedEntries = useMemo(() => catalog.filter((e) => e.category === 'hosted'), [catalog]);
  const selfHostedEntries = useMemo(
    () => catalog.filter((e) => e.category === 'self_hosted'),
    [catalog],
  );
  const customEntries = useMemo(() => catalog.filter((e) => e.category === 'custom'), [catalog]);

  const loadData = useCallback(async () => {
    setLoading(true);
    try {
      const [nextConnections, nextAdapters, nextCatalog] = await Promise.all([
        assistantClient.listProviderConnections(),
        assistantClient.listAvailableProviderAdapters().catch(() => []),
        assistantClient.listProviderCatalog().catch(() => []),
      ]);
      // Listing retries queued keyring cleanup; read its remaining count afterward.
      const remainingCleanup = await assistantClient.getProviderPendingCleanupCount();
      setConnections(nextConnections || []);
      setPendingCleanupCount(remainingCleanup);
      setAdapters(nextAdapters || []);
      setCatalog(nextCatalog || []);
      setError(null);
      return remainingCleanup;
    } catch (err) {
      console.error('[AssistantProviderSettings] Failed to load:', err);
      setError('Failed to load provider connections.');
      return null;
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- initial-load + cross-tab event listener: the first mount fetches provider data once, and CONNECTIONS_CHANGED_EVENT triggers a reload when another view mutates connections. Effect is required for addEventListener/removeEventListener pairing; loadData is a stable useCallback([]).
    loadData();
    window.addEventListener(CONNECTIONS_CHANGED_EVENT, loadData);
    return () => window.removeEventListener(CONNECTIONS_CHANGED_EVENT, loadData);
  }, [loadData]);

  useEffect(() => {
    if (!isCliAdapter) {
      // eslint-disable-next-line react-hooks/set-state-in-effect -- CLI adapter model fetch keyed on isCliAdapter/form.protocolId: clears CLI models when the selected provider is not CLI-backed, otherwise fetches its static model list with a cancellation guard. Effect is required for the async fetch + cleanup; the rule cannot model the isCliAdapter branch.
      setDescriptorModels([]);
      return undefined;
    }
    let cancelled = false;
    (async () => {
      try {
        const models = await assistantClient.listProviderDescriptorModels(form.protocolId);
        if (cancelled) return;
        setDescriptorModels(models || []);
      } catch (err) {
        console.error('[AssistantProviderSettings] Failed to load CLI models:', err);
        if (!cancelled) setDescriptorModels([]);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [isCliAdapter, form.protocolId]);

  const beginCreate = useCallback(() => {
    setEditingId(null);
    setEditSecretHint(null);
    setSelectedEntry(null);
    setFormError(null);
    setStorageFailure(null);
    setSuccess(null);
    setProbeModels([]);
    setShowAdvancedUrl(false);
    setPickerOpen(true);
  }, []);

  const chooseCatalogEntry = useCallback((entry: ProviderCatalogEntry) => {
    setEditingId(null);
    setEditSecretHint(null);
    setSelectedEntry(entry);
    setProbeModels([]);
    setShowAdvancedUrl(false);
    setForm({
      ...initialForm,
      name: entry.displayName,
      protocolId: entry.protocolId,
      providerId: entry.id,
      baseUrl: entry.defaultBaseUrl || '',
      authMode: 'developer_api_key',
    });
    setFormError(null);
    setStorageFailure(null);
    setSuccess(null);
    setPickerOpen(false);
    setFormOpen(true);
  }, []);

  const chooseCliAdapter = useCallback((adapter: ProviderDescriptor) => {
    setEditingId(null);
    setEditSecretHint(null);
    setSelectedEntry(null);
    setProbeModels([]);
    setShowAdvancedUrl(false);
    setForm({
      ...initialForm,
      name: adapter.displayName,
      protocolId: adapter.id,
      providerId: adapter.id,
      baseUrl: '',
      authMode: 'subscription_login',
    });
    setFormError(null);
    setStorageFailure(null);
    setSuccess(null);
    setPickerOpen(false);
    setFormOpen(true);
  }, []);

  const beginEdit = useCallback(
    (connection: ProviderConnection) => {
      const nextSelectedEntry = catalogEntryForConnection(connection, catalog);
      const nextProviderId = nextSelectedEntry?.id || displayProviderIdForConnection(connection, catalog);
      setEditingId(connection.id);
      setSelectedEntry(nextSelectedEntry);
      setProbeModels([]);
      // Hosted connections store their default URL, so only a different one
      // counts as an override.
      setShowAdvancedUrl(
        Boolean(connection.baseUrl)
        && normalizeBaseUrl(connection.baseUrl) !== normalizeBaseUrl(nextSelectedEntry?.defaultBaseUrl),
      );
      setForm({
        id: connection.id,
        name: connection.name,
        protocolId: connection.protocolId,
        providerId: nextProviderId,
        apiKey: '',
        baseUrl: connection.baseUrl || '',
        modelId: connection.modelId,
        enabled: connection.enabled,
        authMode: connection.authMode || null,
        envRows: rowsFromEntries(connection.env),
      });
      setFormError(null);
      setStorageFailure(null);
      setSuccess(null);
      setFormOpen(true);
      // Lazy hint fetch: one keyring read, only for the connection the user
      // actually opened. Cleared first so a stale hint never shows.
      setEditSecretHint(null);
      assistantClient
        .getProviderSecretHint(connection.id)
        .then((hint) => setEditSecretHint(hint))
        .catch(() => setEditSecretHint(null));
    },
    [catalog],
  );

  const closePicker = useCallback(() => setPickerOpen(false), []);
  const closeForm = useCallback(() => {
    if (saving) return;
    setFormOpen(false);
    setForm(initialForm);
    setFormError(null);
    setStorageFailure(null);
    setEditingId(null);
    setSelectedEntry(null);
    setProbeModels([]);
  }, [saving]);

  // Both of these portal to <body> above the Settings modal hosting this
  // pane, so Escape has to reach them and stop there. Never both at once:
  // choosing a provider closes the picker as it opens the form.
  useOverlayLayer(pickerOpen, closePicker);
  useOverlayLayer(formOpen, closeForm);

  // Consume a 'new' deep link once per mount, after the catalog has loaded.
  const consumedInitialActionRef = useRef(false);
  useEffect(() => {
    if (initialAction !== 'new' || loading || consumedInitialActionRef.current) return;
    consumedInitialActionRef.current = true;
    beginCreate();
  }, [initialAction, loading, beginCreate]);

  const handleLoadModels = useCallback(async () => {
    setProbing(true);
    setFormError(null);
    try {
      const models = await assistantClient.probeCatalogModels({
        protocolId: form.protocolId,
        connectionId: editingId,
        providerId: selectedEntry?.id || form.providerId || null,
        baseUrl: form.baseUrl.trim() || selectedEntry?.defaultBaseUrl || null,
        apiKey: form.apiKey.trim() || null,
      });
      setProbeModels(models || []);
      if (!models || models.length === 0) {
        setFormError('No models returned — you can still type a model id manually.');
      }
    } catch (err) {
      console.error('[AssistantProviderSettings] Model probe failed:', err);
      setProbeModels([]);
      setFormError(
        typeof err === 'string'
          ? err
          : 'Could not list models — check the key/endpoint, or type a model id manually.',
      );
    } finally {
      setProbing(false);
    }
  }, [editingId, form.protocolId, form.providerId, form.baseUrl, form.apiKey, selectedEntry]);

  const handleSubmit = useCallback(async (credentialStorage: 'native' | 'session' = 'native') => {
    if (!form.name.trim()) {
      setFormError('Connection name is required.');
      return;
    }
    if (!isCliAdapter && !form.modelId.trim()) {
      setFormError('Model ID is required.');
      return;
    }
    if (!editingId && !isCliAdapter && requiresKey && !form.apiKey.trim()) {
      setFormError('API key is required for new connections.');
      return;
    }
    if (baseUrlMissing) {
      setFormError('Base URL is required for a custom provider.');
      return;
    }
    const envError = isCliAdapter ? envRowsError(form.envRows) : null;
    if (envError) {
      setFormError(envError);
      return;
    }

    setSaving(true);
    setStorageFailure(null);
    setFormError(null);
    setSuccess(null);

    const authMode: AuthMode | null = isCliAdapter ? 'subscription_login' : form.authMode ?? null;
    const brandId = form.providerId || form.protocolId;
    // Only CLI connections spawn a process; API connections have no env.
    const env = isCliAdapter ? rowsToEnvVars(form.envRows) : undefined;

    try {
      if (editingId) {
        await assistantClient.updateProviderConnection({
          id: editingId,
          name: form.name.trim(),
          protocolId: form.protocolId,
          providerId: brandId,
          apiKey: isCliAdapter ? null : form.apiKey.trim() || null,
          ...(credentialStorage === 'session' ? { credentialStorage } : {}),
          authMode,
          baseUrl: form.baseUrl.trim() || null,
          modelId: form.modelId.trim(),
          accountLabel: null,
          enabled: form.enabled,
          // The full list replaces the stored env, so removing every row
          // clears it; a stored secret sent without a value is kept.
          env,
        });
        setSuccess(credentialStorage === 'session' ? 'Connection updated. New secrets are available for this app session.' : 'Connection updated.');
      } else {
        await assistantClient.createProviderConnection({
          name: form.name.trim(),
          protocolId: form.protocolId,
          providerId: brandId,
          apiKey: isCliAdapter ? null : form.apiKey.trim() || null,
          ...(credentialStorage === 'session' ? { credentialStorage } : {}),
          authMode,
          baseUrl: form.baseUrl.trim() || null,
          modelId: form.modelId.trim(),
          accountLabel: null,
          env: env?.length ? env : undefined,
        });
        setSuccess(credentialStorage === 'session' ? 'Connection created. New secrets are available for this app session.' : 'Connection created.');
      }

      setFormOpen(false);
      setForm(initialForm);
      setEditingId(null);
      setSelectedEntry(null);
      await loadData();
      notifySettingsChanged(CONNECTIONS_CHANGED_EVENT);
    } catch (err) {
      const failure = credentialStoreFailure(err);
      const hasTypedSecret = Boolean(!isCliAdapter && form.apiKey.trim())
        || Boolean(isCliAdapter && form.envRows.some((row) => row.secret && row.key.trim() && row.value.trim()));
      if (failure) {
        setFormError(credentialStoreMessage(err, failure));
        if (isLinux() && credentialStorage === 'native' && hasTypedSecret) setStorageFailure(failure);
      } else {
        setFormError(typeof err === 'string' ? err : err instanceof Error ? err.message : 'Failed to save provider connection.');
      }
    } finally {
      setSaving(false);
    }
  }, [editingId, form, isCliAdapter, requiresKey, baseUrlMissing, loadData]);

  const handleDelete = useCallback(async (connection: ProviderConnection) => {
    const confirmed = await askOnce(`Delete provider connection "${connection.name}"? This cannot be undone.`, {
      title: 'Delete connection?',
      kind: 'warning',
      okLabel: 'Delete',
      cancelLabel: 'Cancel',
    });
    if (!confirmed) return;

    setDeletingId(connection.id);
    setError(null);
    setSuccess(null);
    try {
      const result = await assistantClient.deleteProviderConnection(connection.id);
      if (!result.removed) {
        await loadData();
        setError('Connection was not found. Provider Settings has been refreshed.');
        return;
      }
      if (editingId === connection.id) {
        setFormOpen(false);
        setEditingId(null);
      }
      const remainingCleanup = await loadData();
      notifySettingsChanged(CONNECTIONS_CHANGED_EVENT);
      setSuccess(result.pendingCredentialCleanup && remainingCleanup !== 0
        ? `Connection deleted. ${CREDENTIAL_CLEANUP_MESSAGE}`
        : 'Connection deleted.');
    } catch (err) {
      console.error('[AssistantProviderSettings] Delete failed:', err);
      setError(typeof err === 'string' ? err : err instanceof Error ? err.message : 'Failed to delete provider connection.');
    } finally {
      setDeletingId(null);
    }
  }, [editingId, loadData]);

  const handleTest = useCallback(async (connectionId: string) => {
    setTestingId(connectionId);
    setError(null);
    setSuccess(null);
    try {
      const result = await assistantClient.testProviderConnection(connectionId);
      if (result.success) {
        setSuccess('Connection test succeeded.');
      } else {
        setError(result.error || 'Connection test failed.');
      }
    } catch (err) {
      console.error('[AssistantProviderSettings] Test failed:', err);
      setError(typeof err === 'string' ? err : err instanceof Error ? err.message : 'Failed to test provider connection.');
    } finally {
      setTestingId(null);
    }
  }, []);

  // Model quick-pick list: live probe > catalog curated > CLI static list.
  const quickPickModels: ModelInfo[] =
    probeModels.length > 0
      ? probeModels
      : selectedEntry && selectedEntry.curatedModels.length > 0
        ? selectedEntry.curatedModels
        : isCliAdapter
          ? descriptorModels
          : [];

  const providerHeaderName = selectedEntry?.displayName || selectedAdapter?.displayName || form.providerId;
  const missingCliSecrets = (connection: ProviderConnection) =>
    connection.env?.filter((entry) => entry.secret && entry.sessionSecretMissing).length ?? 0;
  const isSessionConnection = (connection: ProviderConnection) =>
    connection.credentialStorage === 'session'
    || Boolean(connection.env?.some((entry) => entry.secretRef?.startsWith('provider-session::')));

  if (loading) {
    return (
      <div className={styles.container}>
        <div className={styles.loadingState}>
          <LoadingIcon />
          <span>Loading provider connections...</span>
        </div>
      </div>
    );
  }

  const renderPickerCard = (
    key: string,
    providerId: string,
    title: string,
    subtitle: string,
    onClick: () => void,
  ) => (
    <button
      key={key}
      type="button"
      onClick={onClick}
      style={{
        display: 'flex',
        alignItems: 'center',
        gap: '10px',
        textAlign: 'left',
        padding: '10px 12px',
        borderRadius: '10px',
        border: '1px solid var(--color-border-light)',
        background: 'var(--color-bg-elevated)',
        cursor: 'pointer',
        width: '100%',
      }}
    >
      <ProviderLogo providerId={providerId} size={32} />
      <span style={{ display: 'flex', flexDirection: 'column', minWidth: 0 }}>
        <span style={{ fontSize: '13px', fontWeight: 600, color: 'var(--color-text-primary)' }}>{title}</span>
        <span
          style={{
            fontSize: '11px',
            color: 'var(--color-text-secondary)',
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
          }}
        >
          {subtitle}
        </span>
      </span>
    </button>
  );

  const gridStyle: React.CSSProperties = {
    display: 'grid',
    gridTemplateColumns: 'repeat(auto-fill, minmax(210px, 1fr))',
    gap: '8px',
    marginBottom: '16px',
  };
  const groupLabelStyle: React.CSSProperties = {
    fontSize: '11px',
    fontWeight: 700,
    textTransform: 'uppercase',
    letterSpacing: '0.04em',
    color: 'var(--color-text-secondary)',
    margin: '4px 0 8px',
  };

  return (
    <div className={styles.container}>
      <div className={styles.sectionHeader}>
        <div style={{ display: 'flex', alignItems: 'flex-start', justifyContent: 'space-between', gap: '12px' }}>
          <h3 className={styles.sectionTitle}>Assistant Provider Connections</h3>
          <button
            type="button"
            className={modalStyles.addButton}
            style={{ padding: '8px 14px', flexShrink: 0 }}
            onClick={beginCreate}
          >
            + Add Connection
          </button>
        </div>
        <p className={styles.sectionDescription}>
          Pick a provider from the list — endpoint and models are prefilled — or configure a local
          CLI agent (Claude Code, Codex, OpenCode). Click a connection to edit it.
        </p>
      </div>

      {error && (
        <div className={styles.errorBanner}>
          <span>{error}</span>
        </div>
      )}

      {pendingCleanupCount > 0 && (
        <div className={styles.cleanupBanner} role="status">
          {CREDENTIAL_CLEANUP_MESSAGE}
        </div>
      )}

      {success && (
        <div style={{
          display: 'flex',
          alignItems: 'center',
          gap: '8px',
          padding: '12px 16px',
          background: 'rgba(16, 185, 129, 0.1)',
          border: '1px solid rgba(16, 185, 129, 0.3)',
          borderRadius: '8px',
          color: 'var(--color-success, #10b981)',
          fontSize: '13px',
        }}>
          <CheckIcon />
          <span>{success}</span>
        </div>
      )}

      {connections.length === 0 ? (
        <div className={styles.noProviders}>
          No provider connections yet. Click &ldquo;Add Connection&rdquo; to set up your first one.
        </div>
      ) : (
        <div className={styles.providerList}>
          {connections.map((connection) => (
            <div
              key={connection.id}
              className={`${styles.providerItem} ${editingId === connection.id ? styles.selected : ''} ${!connection.enabled ? styles.unavailable : ''}`}
              onClick={() => beginEdit(connection)}
              role="button"
              tabIndex={0}
              onKeyDown={(event) => {
                if (event.key === 'Enter' || event.key === ' ') {
                  event.preventDefault();
                  beginEdit(connection);
                }
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: '10px', minWidth: 0, flex: 1 }}>
                <ProviderLogo providerId={displayProviderIdForConnection(connection, catalog)} size={28} />
                <div className={styles.providerInfo}>
                  <div className={styles.providerMain}>
                    <span className={styles.providerName}>{connection.name}</span>
                    <span className={styles.providerVersion}>{connection.enabled ? 'enabled' : 'disabled'}</span>
                    {connection.authMode === 'subscription_login' && (
                      <span className={styles.providerVersion}>via CLI</span>
                    )}
                    {isSessionConnection(connection) && (
                      <span className={styles.providerVersion}>session-only secrets</span>
                    )}
                    {(connection.sessionCredentialMissing || missingCliSecrets(connection) > 0) && (
                      <span className={styles.providerVersion}>re-entry required</span>
                    )}
                  </div>
                  {connection.pendingCredentialCleanup && (
                    <span className={styles.pendingCleanupNotice}>
                      {CREDENTIAL_CLEANUP_MESSAGE}
                    </span>
                  )}
                  <span className={styles.providerCommand}>
                    <code>{connection.modelId.trim() || 'default model'}</code> • <code>
                      {connection.authMode === 'subscription_login'
                        ? (connection.baseUrl || CLI_BINARY_PLACEHOLDERS[connection.protocolId] || connection.protocolId)
                        : (connection.baseUrl || defaultBaseUrlFor(catalogEntryForConnection(connection, catalog), connection.protocolId))}
                    </code>
                  </span>
                </div>
              </div>
              <div style={{ display: 'flex', gap: '8px', marginLeft: '12px' }}>
                <button
                  type="button"
                  style={secondaryButtonStyle}
                  onClick={(event) => {
                    event.stopPropagation();
                    handleTest(connection.id);
                  }}
                  disabled={testingId === connection.id}
                >
                  {testingId === connection.id ? 'Testing…' : 'Test'}
                </button>
                <button
                  type="button"
                  style={secondaryButtonStyle}
                  onClick={(event) => {
                    event.stopPropagation();
                    handleDelete(connection);
                  }}
                  disabled={deletingId === connection.id}
                >
                  {deletingId === connection.id ? 'Deleting…' : 'Delete'}
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      <div className={styles.hint}>
        <p>
          Provider credentials normally use your OS keychain. Session-only secrets, when chosen on Linux, last until this app closes and must be re-entered after restart. The first enabled connection becomes the default for non-agent tabs until the user switches it from the tab context.
        </p>
      </div>

      {/* Step 1 — catalog picker */}
      {pickerOpen && ReactDOM.createPortal(
        <div className={modalStyles.overlay} onClick={(event) => event.target === event.currentTarget && closePicker()}>
          <div className={modalStyles.modal} style={{ width: '680px', maxWidth: '92vw' }} onClick={(event) => event.stopPropagation()}>
            <div className={modalStyles.header}>
              <h2 className={modalStyles.title}>Choose a provider</h2>
              <button className={modalStyles.closeButton} onClick={closePicker} title="Close">
                <CloseIcon />
              </button>
            </div>
            <div style={{ padding: '4px 20px 20px', overflowY: 'auto', maxHeight: '70vh' }}>
              {hostedEntries.length > 0 && (
                <>
                  <div style={groupLabelStyle}>Hosted</div>
                  <div style={gridStyle}>
                    {hostedEntries.map((entry) =>
                      renderPickerCard(entry.id, entry.id, entry.displayName, entry.description, () => chooseCatalogEntry(entry)),
                    )}
                  </div>
                </>
              )}
              {cliAdapters.length > 0 && (
                <>
                  <div style={groupLabelStyle}>Local CLI (uses your subscription)</div>
                  <div style={gridStyle}>
                    {cliAdapters.map((adapter) =>
                      renderPickerCard(adapter.id, adapter.id, adapter.displayName, 'Runs through the local CLI', () => chooseCliAdapter(adapter)),
                    )}
                  </div>
                </>
              )}
              {selfHostedEntries.length > 0 && (
                <>
                  <div style={groupLabelStyle}>Self-hosted / local</div>
                  <div style={gridStyle}>
                    {selfHostedEntries.map((entry) =>
                      renderPickerCard(entry.id, entry.id, entry.displayName, entry.description, () => chooseCatalogEntry(entry)),
                    )}
                  </div>
                </>
              )}
              {customEntries.length > 0 && (
                <>
                  <div style={groupLabelStyle}>Custom</div>
                  <div style={gridStyle}>
                    {customEntries.map((entry) =>
                      renderPickerCard(entry.id, entry.id, entry.displayName, entry.description, () => chooseCatalogEntry(entry)),
                    )}
                  </div>
                </>
              )}
            </div>
          </div>
        </div>,
        document.body,
      )}

      {/* Step 2 — preset-aware form */}
      {formOpen && ReactDOM.createPortal(
        <div className={modalStyles.overlay} onClick={(event) => event.target === event.currentTarget && closeForm()}>
          <div className={modalStyles.modal} style={{ width: '560px' }} onClick={(event) => event.stopPropagation()}>
            <div className={modalStyles.header}>
              <h2 className={modalStyles.title} style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
                <ProviderLogo providerId={form.providerId} size={24} />
                {editingId ? 'Edit Connection' : `Add ${providerHeaderName}`}
              </h2>
              <button className={modalStyles.closeButton} onClick={closeForm} disabled={saving} title="Close">
                <CloseIcon />
              </button>
            </div>

            <form
              className={modalStyles.form}
              onSubmit={(event) => {
                event.preventDefault();
                handleSubmit();
              }}
            >
              {formError && <div className={modalStyles.errorBanner} role="alert">{formError}</div>}
              {storageFailure && (
                <div className={styles.sessionChoice}>
                  <p>Save the typed secrets for this app session? They will be cleared when the app closes. You will need to re-enter them after restart.</p>
                  <button type="button" className={modalStyles.submitButton} onClick={() => handleSubmit('session')} disabled={saving}>
                    Save for this app session
                  </button>
                </div>
              )}
              {editingConnection?.sessionCredentialMissing && (
                <p className={styles.reentryNotice} role="status">This connection’s session API key was cleared when the app closed. Re-enter it below to use the connection.</p>
              )}
              {editingConnection && missingCliSecrets(editingConnection) > 0 && (
                <p className={styles.reentryNotice} role="status">Session-only CLI secrets were cleared when the app closed. Re-enter the marked values below to use this connection.</p>
              )}

              <div className={modalStyles.field}>
                <label className={modalStyles.label} htmlFor="provider-conn-name">Connection Name</label>
                <input
                  id="provider-conn-name"
                  className={modalStyles.input}
                  type="text"
                  value={form.name}
                  onChange={(e) => setForm((current) => ({ ...current, name: e.target.value }))}
                  placeholder="e.g. Personal OpenAI"
                  disabled={saving}
                  autoFocus
                />
              </div>

              {isCliAdapter && (
                <div className={modalStyles.quickConnect}>
                  <p className={modalStyles.sectionDescription}>
                    This provider runs through your local <strong>{providerHeaderName}</strong> CLI
                    using its own authentication (typically a paid subscription). Make sure the binary is
                    installed and you have signed in (e.g. <code>claude /login</code>, <code>codex login</code>, or <code>opencode auth login</code>) in your terminal
                    before testing this connection. No API key is stored.
                  </p>
                </div>
              )}

              {!isCliAdapter && (
                <div className={modalStyles.field}>
                  <label className={modalStyles.label} htmlFor="provider-conn-api-key">
                    API Key{' '}
                    {requiresKey && !editingId && <span className={modalStyles.required}>*</span>}
                    {!requiresKey && <span style={{ fontWeight: 400, opacity: 0.7 }}>(optional)</span>}
                  </label>
                  <input
                    id="provider-conn-api-key"
                    className={modalStyles.input}
                    type="password"
                    value={form.apiKey}
                    onChange={(e) => setForm((current) => ({ ...current, apiKey: e.target.value }))}
                    placeholder={apiKeyPlaceholder(Boolean(editingId), editSecretHint)}
                    aria-describedby={editingConnection?.sessionCredentialMissing ? 'provider-conn-api-key-reentry' : requiresKey ? undefined : 'provider-conn-api-key-hint'}
                    disabled={saving}
                  />
                  {editingConnection?.sessionCredentialMissing && (
                    <p id="provider-conn-api-key-reentry" className={modalStyles.hint}>Re-enter the key to restore this connection; leave it blank to save other settings without restoring access.</p>
                  )}
                  {!requiresKey && (
                    <p id="provider-conn-api-key-hint" className={modalStyles.sectionDescription}>
                      Only needed if the server is set up to require a key. Make sure the server is running at the endpoint below.
                    </p>
                  )}
                  {requiresKey && selectedEntry?.docsUrl && (
                    <a
                      href={selectedEntry.docsUrl}
                      onClick={(event) => {
                        event.preventDefault();
                        if (!selectedEntry.docsUrl) return;
                        openExternal(selectedEntry.docsUrl).catch((err) => {
                          console.error('[AssistantProviderSettings] Failed to open provider docs:', err);
                        });
                      }}
                      style={{ fontSize: '11px', color: 'var(--color-primary)', marginTop: '4px', display: 'inline-block' }}
                    >
                      Where do I get an API key? ↗
                    </a>
                  )}
                </div>
              )}

              <div className={modalStyles.field}>
                <label className={modalStyles.label} htmlFor="provider-conn-model">
                  Model ID{' '}
                  {isCliAdapter && <span style={{ fontWeight: 400, opacity: 0.7 }}>(optional)</span>}
                </label>
                {quickPickModels.length > 0 && (
                  <select
                    className={modalStyles.select}
                    style={{ marginBottom: '6px' }}
                    value={quickPickModels.some((m) => m.id === form.modelId) ? form.modelId : ''}
                    onChange={(e) => setForm((current) => ({ ...current, modelId: e.target.value }))}
                    disabled={saving}
                  >
                    <option value="">
                      {isCliAdapter ? "Default (CLI's configured model)" : 'Pick a model…'}
                    </option>
                    {quickPickModels.map((model) => (
                      <option key={model.id} value={model.id}>
                        {model.displayName === model.id ? model.id : `${model.displayName} (${model.id})`}
                      </option>
                    ))}
                  </select>
                )}
                <div style={{ display: 'flex', gap: '8px' }}>
                  <input
                    id="provider-conn-model"
                    className={modalStyles.input}
                    style={{ flex: 1 }}
                    type="text"
                    value={form.modelId}
                    onChange={(e) => setForm((current) => ({ ...current, modelId: e.target.value }))}
                    placeholder={isCliAdapter ? 'Leave blank to use the CLI default' : 'e.g. gpt-4o-mini'}
                    disabled={saving}
                  />
                  {!isCliAdapter && (
                    <button
                      type="button"
                      style={{ ...secondaryButtonStyle, whiteSpace: 'nowrap' }}
                      onClick={handleLoadModels}
                      aria-describedby={baseUrlMissing ? 'provider-conn-load-models-hint' : undefined}
                      disabled={saving || probing || baseUrlMissing}
                    >
                      {probing ? 'Loading…' : 'Load models'}
                    </button>
                  )}
                </div>
                {baseUrlMissing && (
                  <p id="provider-conn-load-models-hint" className={modalStyles.hint}>
                    Enter the base URL below to load models.
                  </p>
                )}
              </div>

              {/* Endpoint: CLI binary path, editable base URL, or locked-with-override */}
              {isCliAdapter ? (
                <div className={modalStyles.field}>
                  <label className={modalStyles.label} htmlFor="provider-conn-base-url">CLI binary path (optional)</label>
                  <input
                    id="provider-conn-base-url"
                    className={modalStyles.input}
                    type="text"
                    value={form.baseUrl}
                    onChange={(e) => setForm((current) => ({ ...current, baseUrl: e.target.value }))}
                    placeholder={CLI_BINARY_PLACEHOLDERS[form.protocolId] || 'claude'}
                    disabled={saving}
                  />
                </div>
              ) : baseUrlLocked && !showAdvancedUrl ? (
                <div className={modalStyles.field}>
                  <label className={modalStyles.label}>Endpoint</label>
                  <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                    <code style={{ fontSize: '12px', color: 'var(--color-text-secondary)' }}>
                      {selectedEntry?.defaultBaseUrl}
                    </code>
                    <button
                      type="button"
                      style={secondaryButtonStyle}
                      onClick={() => {
                        setShowAdvancedUrl(true);
                        setForm((current) => ({
                          ...current,
                          baseUrl: current.baseUrl || selectedEntry?.defaultBaseUrl || '',
                        }));
                      }}
                      disabled={saving}
                    >
                      Advanced: override
                    </button>
                  </div>
                </div>
              ) : (
                <div className={modalStyles.field}>
                  <label className={modalStyles.label} htmlFor="provider-conn-base-url">
                    Base URL {baseUrlRequired && <span className={modalStyles.required}>*</span>}
                  </label>
                  <input
                    id="provider-conn-base-url"
                    className={modalStyles.input}
                    type="text"
                    value={form.baseUrl}
                    onChange={(e) => setForm((current) => ({ ...current, baseUrl: e.target.value }))}
                    placeholder={isCustomEntry
                      ? CUSTOM_BASE_URL_EXAMPLES[form.protocolId]
                      : defaultBaseUrlFor(selectedEntry, form.protocolId)}
                    aria-describedby={showOfficialApiWarning ? 'provider-conn-base-url-warning' : undefined}
                    disabled={saving}
                  />
                  {showOfficialApiWarning && (
                    <p id="provider-conn-base-url-warning" className={modalStyles.hint}>
                      No base URL is set, so requests and this connection's API key go to {defaultBaseUrlFor(selectedEntry, form.protocolId)}.
                    </p>
                  )}
                </div>
              )}

              {isCliAdapter && (
                <EnvVarEditor
                  label="Environment variables"
                  description="Passed to the CLI process, e.g. CLAUDE_CONFIG_DIR to use another account. Values are used as-is, so write full paths rather than ~."
                  addLabel="Add variable"
                  rows={form.envRows}
                  onChange={(envRows) => setForm((current) => ({ ...current, envRows }))}
                  disabled={saving}
                  sessionOption={isLinux()}
                />
              )}

              {editingId && (
                <label className={modalStyles.checkboxOption}>
                  <input
                    type="checkbox"
                    checked={form.enabled}
                    onChange={(e) => setForm((current) => ({ ...current, enabled: e.target.checked }))}
                    disabled={saving}
                  />
                  Enabled
                </label>
              )}

              <div className={modalStyles.actions}>
                <button type="button" className={modalStyles.cancelButton} onClick={closeForm} disabled={saving}>
                  Cancel
                </button>
                <button type="submit" className={modalStyles.submitButton} disabled={saving}>
                  {saving ? 'Saving…' : editingId ? 'Save Connection' : 'Add Connection'}
                </button>
              </div>
            </form>
          </div>
        </div>,
        document.body
      )}
    </div>
  );
};

export default AssistantProviderSettings;
