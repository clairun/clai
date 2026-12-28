//! Startup of the core, with no window or Tauri app: the shared state, the
//! directories and databases it needs, and the runs a restart left pending.
//! The desktop calls these steps in the order its windows need.

use std::sync::Arc;

use crate::assistant::auth::secrets::CredentialStorageMode;
use crate::assistant::host::EngineHost;
use crate::config::workspace_config;
use crate::{assistant, db, paths, providers, workspace_index};
use crate::{AppState, ConfigManager, WorkspaceIndex};

/// Sets up the process's log: `RUST_LOG` chooses what is logged, and
/// `default_level` does when it is unset or invalid.
pub fn init_logging<W>(writer: W, default_level: &str)
where
    W: for<'writer> tracing_subscriber::fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level)),
        )
        .with_writer(writer)
        .init();
}

/// Loads the configuration and finds the workspaces. Writes only when it
/// migrates `config.json`. `credential_storage` replaces the configured
/// mode for this process, without saving it.
pub fn load_state(credential_storage: Option<CredentialStorageMode>) -> Result<AppState, String> {
    // Install the process-wide rustls CryptoProvider before any TLS handshake.
    // rmcp's HTTP MCP transport builds a reqwest 0.13 (rustls 0.23) client, and
    // rustls 0.23 panics with "No provider set" if no default provider is
    // installed — which crashed the worker the first time an HTTPS MCP server
    // (e.g. Netdata Cloud) was contacted, hanging tool discovery. `ring` is the
    // backend already in our dependency tree. Idempotent: ignore the Err that
    // signals a provider was already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config_manager = ConfigManager::new().map_err(|error| error.to_string())?;
    let config = config_manager.get();
    // Before anything saves a secret.
    assistant::auth::secrets::set_mode(assistant::auth::secrets::resolve(
        config.credential_storage,
        credential_storage,
    ));
    Ok(AppState::new(config_manager, WorkspaceIndex::scan(&config)))
}

/// Creates the directories the sandbox protects. It hides or refuses a
/// directory only once it exists, so this runs before any run compiles a
/// grant over them.
pub fn prepare_directories() {
    let agents_root = paths::clai_agents_root();
    if let Err(e) = std::fs::create_dir_all(&agents_root) {
        tracing::warn!(path = %agents_root.display(), "Failed to create agents directory: {}", e);
    }
    #[cfg(unix)]
    assistant::sandbox::filesystem::ensure_credentials_dir(&paths::clai_home());
}

/// First-run convenience: if the user has no provider connections yet,
/// registers a connection for each supported provider CLI found, so the app
/// is usable without a manual trip to Settings. The model is left empty so
/// the CLI uses its own configured default.
pub fn register_detected_providers(config_manager: &ConfigManager) {
    if config_manager.get().provider_connections.is_empty() {
        for provider_id in providers::detect_supported_cli_providers() {
            let now = chrono::Utc::now().timestamp_millis();
            let id = uuid::Uuid::new_v4().to_string();
            let name = crate::assistant::providers::registry::get_provider_descriptor(provider_id)
                .map(|d| d.display_name)
                .unwrap_or_else(|| provider_id.to_string());
            let connection = crate::assistant::types::ProviderConnection {
                secret_ref: format!("provider-connection::{}", id),
                id,
                name,
                protocol_id: provider_id.to_string(),
                provider_id: provider_id.to_string(),
                auth_mode: crate::assistant::types::AuthMode::SubscriptionLogin,
                base_url: None,
                model_id: String::new(),
                thinking_level: None,
                account_label: None,
                enabled: true,
                created_at: now,
                updated_at: now,
                env: Vec::new(),
            };
            match config_manager.add_provider_connection(connection) {
                Ok(()) => tracing::info!(
                    provider_id,
                    "Auto-detected supported provider CLI; registered a connection"
                ),
                Err(e) => tracing::warn!(
                    provider_id,
                    error = %e,
                    "Failed to register auto-detected provider connection"
                ),
            }
        }
    }
}

/// Opens every workspace database, or creates the first workspace.
pub async fn initialize_workspace_storage(state: &AppState) -> Result<(), String> {
    {
        let config = state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?
            .get();
        for dir in config.expanded_workspace_dirs() {
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("Failed to create workspace dir {}: {}", dir.display(), e))?;
        }
    }

    let is_empty = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .by_id
        .is_empty();

    if is_empty {
        let id = uuid::Uuid::new_v4().to_string();
        let manager_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let base = state.workspace_create_target(None)?;
        let root = base.join(&id);
        let mut config = workspace_config::WorkspaceConfig::new(
            id.clone(),
            "Default".to_string(),
            now,
            manager_id,
        );
        // Attach any existing (incl. just-auto-detected) provider so the very
        // first workspace is usable out of the box.
        let connections = state
            .config_manager
            .lock()
            .map_err(|e| format!("Config lock error: {}", e))?
            .get_provider_connections();
        config.attach_default_provider(&connections, now);
        workspace_config::save(&root, &config).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(root.join(".clai").join("memory").join("journal"))
            .map_err(|e| format!("Failed to prepare default workspace: {}", e))?;
        let pool = db::init_workspace_db(&root, &[]).await?;
        let mut index = state
            .workspace_index
            .write()
            .map_err(|e| format!("Workspace index lock error: {}", e))?;
        index.insert_config(root, &config);
        index.attach_pool(id, pool);
        return Ok(());
    }

    let locators = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locators_sorted();

    const MAX_WORKSPACE_DB_INIT_CONCURRENCY: usize = 8;
    let mut pending = tokio::task::JoinSet::new();
    for locator in locators {
        let roster = assistant::workspace_agents::load_workspace_agent_rows(state, &locator.id)
            .unwrap_or_default();
        pending.spawn(async move {
            let id = locator.id;
            let root_path = locator.root_path;
            let result = db::init_workspace_db(&root_path, &roster).await;
            (id, root_path, result)
        });

        if pending.len() >= MAX_WORKSPACE_DB_INIT_CONCURRENCY {
            let Some(joined) = pending.join_next().await else {
                continue;
            };
            attach_workspace_db_result(state, joined)?;
        }
    }

    while let Some(joined) = pending.join_next().await {
        attach_workspace_db_result(state, joined)?;
    }
    Ok(())
}

fn attach_workspace_db_result(
    state: &AppState,
    joined: Result<
        (String, std::path::PathBuf, Result<db::DbPool, String>),
        tokio::task::JoinError,
    >,
) -> Result<(), String> {
    let (id, root_path, result) =
        joined.map_err(|e| format!("Workspace DB initialization task failed: {}", e))?;
    match result {
        Ok(pool) => state
            .workspace_index
            .write()
            .map_err(|e| format!("Workspace index lock error: {}", e))?
            .attach_pool(id, pool),
        Err(error) => state
            .workspace_index
            .write()
            .map_err(|e| format!("Workspace index lock error: {}", e))?
            .record_failure(
                root_path,
                workspace_index::LoadFailureReason::DbCorrupt(error),
            ),
    }
    Ok(())
}

/// Re-dispatches what restart recovery left pending in every open workspace.
/// Workspaces opened later are new, or resume on their next kick.
pub fn resume_open_workspaces(state: &AppState, host: Arc<dyn EngineHost>) {
    let Ok(index) = state.workspace_index.read() else {
        return;
    };
    for locator in index.locators_sorted() {
        let Some(pool) = index.pool(&locator.id) else {
            continue;
        };
        let deps = assistant::engine::AssistantDeps {
            workspace_id: locator.id,
            pool,
            state: state.clone(),
            host: host.clone(),
        };
        tauri::async_runtime::spawn(assistant::dispatcher::resume_workspace(deps));
    }
}
