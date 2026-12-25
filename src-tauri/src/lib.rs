//! CLAI backend runtime.
//!
//! This is the Rust backend for the Tauri-based desktop application.
//! It handles:
//! - HTTP communication with provider services
//! - Exposing functionality to the JavaScript frontend
//! - Scheduled automations with MCP tool integration
//!
//! # Automation Architecture
//!
//! When an automation is enabled, the app runs it through the assistant engine:
//! 1. The scheduler picks the next ready automation
//! 2. The runner prepares a dedicated workspace tab and background session
//! 3. The assistant runtime executes a scheduled turn with built-in and MCP tools
//! 4. The scheduler records completion and schedules the next run
//!
//! # Rust Learning: Module System
//!
//! Rust organizes code into modules. This file (`lib.rs`) is the crate root
//! for library code. We declare submodules with `mod`, making their contents
//! available under `crate::module_name`.
//!
//! ```ignore
//! mod commands;  // Declares src/commands/mod.rs as a module
//!                // Contents accessible as crate::commands::*
//! ```

// Declare our modules
mod agent_craft;
mod agents;
mod assistant;
mod attention_notifications;
mod cli;
mod commands;
mod config;
mod db;
mod fs_removal;
#[cfg(target_os = "linux")]
mod linux_launchers;
#[cfg(target_os = "linux")]
mod linux_notifications;
mod mcp;
mod paths;
mod providers;
mod system_apps;
mod window_core;
mod window_lifecycle;
mod windows_console;
mod workspace_index;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use agents::SharedScheduler;
use tauri::{Emitter, Manager};
use tokio::sync::{watch, Mutex as AsyncMutex};

#[doc(hidden)]
pub use assistant::run_context::resolve_run_context;
#[doc(hidden)]
pub use config::global_agents::{AgentDefinition, AgentSource, ResolvedAgent};
pub use config::{workspace_config, AppConfig, ConfigManager, SkillSourceConfig, WorkspaceConfig};
#[doc(hidden)]
pub use workspace_index::WorkspaceIndex;

/// Re-exports for integration tests. Not part of the public API —
/// the `#[doc(hidden)]` keeps them out of generated docs, and the
/// module's name signals intent at the use site.
#[doc(hidden)]
pub mod runtime {
    pub use crate::assistant::runtime::{cancel_run, live_run_count, register_run, LiveRunKey};
}

/// Shared application state accessible from all commands.
///
/// This struct holds all the shared resources that commands need access to.
/// It's registered with Tauri via `.manage()` and injected into commands
/// via `State<'_, AppState>`.
pub struct AppState {
    /// Configuration manager for providers, automations, and MCP servers.
    pub config_manager: Arc<Mutex<ConfigManager>>,
    /// External MCP client registry.
    pub mcp_client_manager: AsyncMutex<mcp::client::McpClientManager>,
    mcp_discovery:
        watch::Receiver<std::collections::HashMap<String, mcp::client::McpDiscoveryStatus>>,
    /// In-memory MCP OAuth login sessions awaiting browser callback/finish.
    pub pending_mcp_oauth: AsyncMutex<mcp::oauth::McpOAuthSessionRegistry>,
    /// Agent scheduler (manages agent instances)
    pub scheduler: SharedScheduler,
    /// In-flight shell-permission approval requests awaiting user decision.
    pub pending_approvals: assistant::approvals::permissions::PendingApprovals,
    /// In-flight filesystem path-grant requests awaiting user decision.
    pub pending_path_grants: assistant::approvals::path_grants::PendingPathGrants,
    /// In-flight network access requests awaiting user decision.
    pub pending_network_requests: assistant::approvals::network_access::PendingNetworkRequests,
    /// File-backed workspace discovery index.
    pub workspace_index: Arc<RwLock<WorkspaceIndex>>,
    /// Live integrated-terminal sessions (Phase 1 spike).
    pub terminals: commands::terminal::TerminalRegistry,
    /// App update check/install runtime state.
    pub app_updates: commands::app_updates::AppUpdateRuntime,
    storage_ready: watch::Sender<Option<Result<(), String>>>,
}

impl AppState {
    /// Construct application state for integration tests that exercise helper
    /// code without starting a Tauri app.
    #[doc(hidden)]
    pub fn new_for_tests(
        config_manager: ConfigManager,
        workspace_index: WorkspaceIndex,
    ) -> Result<Self, String> {
        let initial_config = config_manager.get();
        let mut mcp_client_manager = mcp::client::McpClientManager::new();
        mcp_client_manager.sync_from_config(&initial_config);

        Ok(Self {
            config_manager: Arc::new(Mutex::new(config_manager)),
            mcp_discovery: mcp_client_manager.discovery_status(),
            mcp_client_manager: AsyncMutex::new(mcp_client_manager),
            pending_mcp_oauth: AsyncMutex::new(mcp::oauth::McpOAuthSessionRegistry::new()),
            scheduler: agents::create_shared_scheduler(),
            pending_approvals: assistant::approvals::permissions::PendingApprovals::new(),
            pending_path_grants: assistant::approvals::path_grants::PendingPathGrants::new(),
            pending_network_requests: Default::default(),
            workspace_index: Arc::new(RwLock::new(workspace_index)),
            terminals: commands::terminal::TerminalRegistry::new(),
            app_updates: commands::app_updates::AppUpdateRuntime::new(),
            storage_ready: watch::channel(None).0,
        })
    }

    /// The workspace's stored configuration plus the roster it currently
    /// resolves to.
    ///
    /// Every entry point that needs to know which agents exist — chat, task
    /// delegation, the scheduler, the settings UI — must resolve here rather
    /// than read agents out of the workspace file, which holds only the Main
    /// and the assignments. Shared edits therefore take effect on the next
    /// resolution, i.e. the next turn.
    pub fn resolve_workspace_roster(
        &self,
        workspace_id: &str,
    ) -> Result<(WorkspaceConfig, Vec<ResolvedAgent>), String> {
        let root = self
            .workspace_root(workspace_id)
            .ok_or_else(|| format!("Workspace not found: {}", workspace_id))?;
        let workspace = workspace_config::load(&root).map_err(|e| e.to_string())?;
        self.resolve_roster_for(workspace)
    }

    /// Resolve a roster from a config the caller already loaded (a locator
    /// walk, or the config a mutation just wrote back).
    ///
    /// A failure to read the catalog is reported, not swallowed: resolving
    /// against a default config would silently produce a workspace whose
    /// teammates had all disappeared.
    pub fn resolve_roster_for(
        &self,
        workspace: WorkspaceConfig,
    ) -> Result<(WorkspaceConfig, Vec<ResolvedAgent>), String> {
        let app = self
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?
            .get();
        let roster = crate::config::global_agents::resolve_roster(&workspace, &app);
        Ok((workspace, roster))
    }

    /// Resolve one local agent id (the Main's, or an assignment's).
    pub fn resolve_workspace_agent(
        &self,
        workspace_id: &str,
        workspace_agent_id: &str,
    ) -> Result<Option<ResolvedAgent>, String> {
        let (_, roster) = self.resolve_workspace_roster(workspace_id)?;
        Ok(roster
            .into_iter()
            .find(|resolved| resolved.agent.id == workspace_agent_id))
    }

    pub fn workspace_root(&self, workspace_id: &str) -> Option<PathBuf> {
        self.workspace_index.read().ok()?.root(workspace_id)
    }

    /// Atomic read-modify-write of a workspace's `config.json`, with the
    /// in-memory workspace index refreshed from the same snapshot.
    ///
    /// Every writer whose result depends on the config it just read MUST go
    /// through this (or [`Self::update_workspace_config_at`]) rather than a
    /// bare `load` → mutate → `save` pair: those race each other as lost
    /// updates (see `workspace_config::update`). The index refresh happens
    /// inside the config update lock, so the index can never end up holding
    /// an older snapshot than the file.
    ///
    /// Returns the closure's value plus the config as saved. Must not be
    /// called while holding a `workspace_index` guard: both entry points take
    /// the index lock underneath the config update lock.
    ///
    /// One caveat inherited from the code this replaced: an `Err` does NOT
    /// always mean nothing was written. A failure to refresh the index (only
    /// possible on a poisoned lock, i.e. after a panic) surfaces after the
    /// file is already saved.
    pub fn update_workspace_config<R>(
        &self,
        workspace_id: &str,
        mutate: impl FnOnce(&mut WorkspaceConfig) -> Result<R, String>,
    ) -> Result<(R, WorkspaceConfig), String> {
        let root = self
            .workspace_root(workspace_id)
            .ok_or_else(|| format!("Workspace not found: {}", workspace_id))?;
        self.update_workspace_config_at(&root, mutate)
    }

    /// Same as [`Self::update_workspace_config`] for callers that already
    /// hold the workspace root — the MCP and skill sweeps, which walk
    /// locators straight out of the index. Same locking rule applies.
    pub fn update_workspace_config_at<R>(
        &self,
        root: &Path,
        mutate: impl FnOnce(&mut WorkspaceConfig) -> Result<R, String>,
    ) -> Result<(R, WorkspaceConfig), String> {
        workspace_config::update(root, mutate, |config| {
            self.workspace_index
                .write()
                .map_err(|e| format!("Workspace index lock error: {}", e))?
                .insert_config(root.to_path_buf(), config);
            Ok(())
        })
    }

    pub fn workspace_create_target(&self, requested: Option<&Path>) -> Result<PathBuf, String> {
        let config = self
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?
            .get();
        let dirs = config.expanded_workspace_dirs();
        let base = match requested {
            Some(path) => {
                let expanded = paths::expand_tilde(path);
                if !dirs.iter().any(|dir| dir == &expanded) {
                    return Err(format!(
                        "Workspace directory is not configured: {}",
                        expanded.display()
                    ));
                }
                expanded
            }
            None if dirs.len() == 1 => dirs[0].clone(),
            None => {
                return Err("Workspace directory must be selected.".to_string());
            }
        };
        Ok(base)
    }

    pub async fn workspace_db(&self, workspace_id: &str) -> Result<db::DbPool, String> {
        if let Some(pool) = self
            .workspace_index
            .read()
            .map_err(|e| format!("Workspace index lock error: {}", e))?
            .pool(workspace_id)
        {
            return Ok(pool);
        }

        let root = self
            .workspace_root(workspace_id)
            .ok_or_else(|| format!("Workspace {} not found", workspace_id))?;
        let roster = assistant::workspace_agents::load_workspace_agent_rows(self, workspace_id)
            .unwrap_or_default();
        let pool = db::init_workspace_db(&root, &roster).await?;
        self.workspace_index
            .write()
            .map_err(|e| format!("Workspace index lock error: {}", e))?
            .attach_pool(workspace_id.to_string(), pool.clone());
        Ok(pool)
    }
}

/// Entry point for the Tauri application.
///
/// # Rust Learning: Conditional Compilation
///
/// `#[cfg_attr(mobile, tauri::mobile_entry_point)]` applies the
/// `mobile_entry_point` attribute only when compiling for mobile.
/// This is how Rust handles platform-specific code.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 220 lines against a 100-line budget; split it, do not raise the budget"
)]
pub fn run() {
    // Initialize tracing (structured logging)
    // In development, this outputs to stderr with colors
    // RUST_LOG env var can control log levels (e.g., RUST_LOG=debug)
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("CLAI starting up...");

    // Install the process-wide rustls CryptoProvider before any TLS handshake.
    // rmcp's HTTP MCP transport builds a reqwest 0.13 (rustls 0.23) client, and
    // rustls 0.23 panics with "No provider set" if no default provider is
    // installed — which crashed the worker the first time an HTTPS MCP server
    // (e.g. Netdata Cloud) was contacted, hanging tool discovery. `ring` is the
    // backend already in our dependency tree. Idempotent: ignore the Err that
    // signals a provider was already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Initialize config manager (loads config from disk or creates default)
    let config_manager = ConfigManager::new().unwrap_or_else(|error| {
        eprintln!("clai: {error}");
        std::process::exit(1);
    });

    let initial_config = config_manager.get();
    // Before anything saves a secret.
    assistant::auth::secrets::set_mode(assistant::auth::secrets::resolve(
        initial_config.credential_storage,
        None,
    ));
    let workspace_index = WorkspaceIndex::scan(&initial_config);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let launch_request = cli::argv_request(&args, &initial_config, &workspace_index)
        .unwrap_or_else(|error| {
            eprintln!("{}", error.message);
            std::process::exit(error.code);
        });

    // Initialize agent scheduler
    let scheduler = agents::create_shared_scheduler();

    // Register default automation definitions and restore enabled instances
    agents::init::initialize_scheduler(&scheduler, &config_manager);

    // Clone scheduler before moving into state (needed for runner and for
    // post-DB population from workspace_agents).
    let runner_scheduler = scheduler.clone();
    let post_db_scheduler = scheduler.clone();

    // Create the shared application state
    let mut mcp_client_manager = mcp::client::McpClientManager::new();
    mcp_client_manager.sync_from_config(&initial_config);
    let state = AppState {
        config_manager: Arc::new(Mutex::new(config_manager)),
        mcp_discovery: mcp_client_manager.discovery_status(),
        mcp_client_manager: AsyncMutex::new(mcp_client_manager),
        pending_mcp_oauth: AsyncMutex::new(mcp::oauth::McpOAuthSessionRegistry::new()),
        scheduler,
        pending_approvals: assistant::approvals::permissions::PendingApprovals::new(),
        pending_path_grants: assistant::approvals::path_grants::PendingPathGrants::new(),
        pending_network_requests: Default::default(),
        workspace_index: Arc::new(RwLock::new(workspace_index)),
        terminals: commands::terminal::TerminalRegistry::new(),
        app_updates: commands::app_updates::AppUpdateRuntime::new(),
        storage_ready: watch::channel(None).0,
    };

    // Build and run the Tauri application
    tauri::Builder::default()
        // Register Tauri plugins. Single-instance goes first: a second launch
        // exits inside `Builder::build`, so it never runs the setup hook, which
        // writes auto-detected providers to config.json and opens the workspace
        // databases, whose restart recovery would mark this instance's live
        // runs failed and its tasks stopped. Everything above this point in
        // `run()` does run in the second process; of it, only
        // `ConfigManager::new` writes, and only when it migrates config.json.
        // Plain launches focus the most recently focused window. Explicit CLI
        // requests are handled after the handoff callback returns.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                dispatch_cli_handoff(app, args).await;
            });
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .on_window_event(window_lifecycle::on_window_event)
        // Make our state available to all commands
        // Commands can access it via State<'_, AppState>
        .manage(state)
        .manage(window_core::WindowRegistry::new())
        .manage(attention_notifications::AttentionNotifications::default())
        // Setup hook - runs after app is built, gives us AppHandle
        .setup(move |app| {
            let mut statuses = app.state::<AppState>().mcp_discovery.clone();
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while statuses.changed().await.is_ok() {
                    let _ = handle.emit("mcp-servers-changed", ());
                }
            });
            // The sandbox hides the agents' craft folders only once their
            // directory exists, so it must exist before any run compiles a
            // grant over it.
            let agents_root = paths::clai_agents_root();
            if let Err(e) = std::fs::create_dir_all(&agents_root) {
                tracing::warn!(path = %agents_root.display(), "Failed to create agents directory: {}", e);
            }
            // Likewise the credentials directory, which no shell may reach.
            #[cfg(unix)]
            assistant::sandbox::filesystem::ensure_credentials_dir(&paths::clai_home());

            use tauri_plugin_notification::NotificationExt;
            let click_app = app.handle().clone();
            app.notification().on_action(move |action| {
                if action.action_id() == "tap" {
                    if let Some(notification) = action.notification() {
                        attention_notifications::on_click(&click_app, notification.id());
                    }
                }
            })?;
            if launch_request != cli::LaunchRequest::New {
                if let Err(error) = build_first_window(app.handle(), &launch_request) {
                    if let cli::LaunchRequest::Open(id) = &launch_request {
                        eprintln!("clai: failed to open workspace {id}: {error}");
                        std::process::exit(1);
                    }
                    return Err(error.into());
                }
            }
            // Here rather than before the builder, so that a second launch,
            // which exits in `Builder::build`, never adds connections to
            // config.json. Runs before the default-workspace bootstrap below so
            // that the first workspace picks the connection up.
            match app.state::<AppState>().config_manager.lock() {
                Ok(config_manager) => register_detected_providers(&config_manager),
                Err(e) => tracing::warn!("Skipping provider auto-detection: {}", e),
            }

            // Keep the app-managed skills repository current without making
            // startup depend on network availability.
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Some(state) = app_handle.try_state::<AppState>() {
                    if let Err(e) = commands::skills::sync_default_skill_source(state.inner()).await
                    {
                        tracing::warn!("Failed to sync default skill source: {}", e);
                    }
                }
            });

            // Open per-workspace DBs and populate the scheduler.
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Some(state) = app_handle.try_state::<AppState>() {
                    let initialized = initialize_workspace_storage(&state).await;
                    if let Err(error) = &initialized {
                        tracing::warn!(%error, "Failed to initialize workspace storage");
                    }
                    #[cfg(target_os = "linux")]
                    if initialized.is_ok() {
                        if let Err(error) = linux_launchers::reconcile(state.inner()) {
                            tracing::warn!(%error, "Failed to reconcile workspace launchers");
                        }
                    }
                    state.storage_ready.send_replace(Some(initialized.clone()));
                    if launch_request == cli::LaunchRequest::New {
                        match initialized {
                            Ok(()) => {
                                match commands::workspace::create_workspace(None, state.inner())
                                    .await
                                {
                                    Ok(id) => {
                                        if let Err(error) = build_first_window(
                                            &app_handle,
                                            &cli::LaunchRequest::Open(id),
                                        ) {
                                            eprintln!(
                                                "clai: failed to open new workspace: {error}"
                                            );
                                            app_handle.exit(1);
                                            return;
                                        }
                                    }
                                    Err(error) => {
                                        eprintln!("clai: {error}");
                                        app_handle.exit(1);
                                        return;
                                    }
                                }
                            }
                            Err(error) => {
                                eprintln!("clai: {error}");
                                app_handle.exit(1);
                                return;
                            }
                        }
                    }
                    resume_open_workspaces(&app_handle, state.inner());
                    agents::init::populate_scheduler_from_workspace_agents(
                        &post_db_scheduler,
                        state.inner(),
                    )
                    .await;
                }
            });

            // Start the agent runner background task
            let app_handle = app.handle().clone();
            agents::start_agent_runner(app_handle, runner_scheduler);

            // Check for app updates after the frontend has had a chance to
            // mount its global notification listener.
            commands::app_updates::spawn_startup_check(app.handle().clone());
            Ok(())
        })
        // Register our custom commands
        // These become available to JS via invoke()
        .invoke_handler(tauri::generate_handler![
            // Window management
            window_core::window_set_view,
            window_core::window_open,
            // App metadata
            commands::app_info::app_version_detail,
            commands::app_info::app_live_run_count,
            // App update commands
            commands::app_updates::get_app_update_status,
            commands::app_updates::check_for_app_update,
            commands::app_updates::install_app_update,
            // Assistant runtime commands
            commands::assistant::assistant_get_session,
            commands::assistant::assistant_delete_session,
            commands::assistant::assistant_count_session_messages,
            commands::assistant::assistant_load_session_messages_page,
            commands::assistant::assistant_get_message,
            commands::assistant::assistant_list_runs,
            commands::assistant::assistant_usage_workspaces,
            commands::assistant::assistant_usage_report,
            commands::assistant::assistant_cancel_usage_report,
            commands::assistant::assistant_get_tool_call_result,
            commands::assistant::assistant_get_tool_call_input,
            commands::assistant::assistant_send_message,
            commands::assistant::assistant_connection_supports_images,
            commands::assistant::assistant_compact_session,
            commands::assistant::assistant_compaction_pause,
            commands::assistant::assistant_delete_queued_message,
            commands::assistant::assistant_edit_queued_message,
            commands::assistant::assistant_submit_user_input,
            commands::assistant::assistant_list_pending_asks,
            commands::assistant::assistant_cancel_run,
            // Fleet page startup state
            commands::fleet::fleet_snapshot,
            // App-level agent library and workspace assignments.
            commands::agent_craft::agent_craft_list,
            commands::agent_craft::agent_craft_read,
            commands::agent_craft::agent_craft_write,
            commands::agent_craft::agent_craft_delete,
            commands::global_agents::agent_definitions_list,
            commands::global_agents::agent_definition_save,
            commands::global_agents::workspace_assign_agent,
            commands::global_agents::workspace_configure_assignment,
            commands::global_agents::workspace_team_policy,
            commands::global_agents::workspace_save_team_policy,
            // MCP server commands
            commands::mcp_servers::get_mcp_servers,
            commands::mcp_servers::get_mcp_server_catalog,
            commands::mcp_servers::create_mcp_server,
            commands::mcp_servers::update_mcp_server,
            commands::mcp_servers::delete_mcp_server,
            commands::mcp_servers::start_mcp_oauth_login,
            commands::mcp_servers::finish_mcp_oauth_login,
            commands::mcp_servers::cancel_mcp_oauth_login,
            commands::mcp_servers::disconnect_mcp_oauth,
            // Provider commands
            // Provider connection commands for app-owned assistant runtime
            commands::credential_storage::credential_storage_status,
            commands::credential_storage::credential_storage_set_mode,
            commands::credential_storage::credential_storage_move,
            commands::provider_connections::provider_connection_list_available,
            commands::provider_connections::provider_catalog_list,
            commands::provider_connections::provider_catalog_probe_models,
            commands::provider_connections::provider_connection_create,
            commands::provider_connections::provider_connection_update,
            commands::provider_connections::provider_connection_delete,
            commands::provider_connections::provider_connection_list,
            commands::provider_connections::provider_connection_secret_hint,
            commands::provider_connections::provider_descriptor_models,
            commands::provider_connections::provider_connection_test,
            // Skill catalog commands
            commands::skills::skills_list,
            commands::skills::skills_catalog,
            commands::skills::skill_source_add,
            commands::skills::skill_source_refresh,
            commands::skills::skill_source_set_enabled,
            commands::skills::skill_source_delete,
            // Integrated terminal
            commands::terminal::terminal_open,
            commands::terminal::terminal_write,
            commands::terminal::terminal_resize,
            commands::terminal::terminal_close,
            commands::system_apps::system_apps_detect,
            commands::system_apps::get_system_apps_settings,
            commands::system_apps::set_system_apps_settings,
            commands::system_apps::open_workspace_path,
            commands::artifact_open::open_workspace_artifact,
            commands::system_apps::workspace_import_files,
            commands::workspace::workspace_get_details,
            commands::workspace::workspace_get_or_create_session,
            commands::workspace::workspace_read_file,
            commands::workspace::workspace_read_file_base64,
            commands::workspace::workspace_list_dir,
            commands::workspace::workspace_search_artifacts,
            commands::workspace::workspace_delete_path,
            commands::workspace::workspace_copy_path,
            commands::workspace::workspace_move_path,
            commands::workspace::workspace_store_image,
            commands::workspace::workspace_pick_and_store_image,
            commands::workspace::workspace_pick_image,
            commands::workspace::workspace_download_file,
            commands::workspace::workspace_update_session_mcp,
            commands::workspace::workspace_set_provider,
            commands::workspace::workspace_list_agents,
            commands::workspace::workspace_task_by_id,
            commands::workspace::workspace_stop_task,
            commands::workspace::workspace_send_task_message,
            commands::workspace::workspace_create,
            commands::workspace::workspace_fork,
            commands::workspace::workspace_list,
            commands::workspace::workspace_run_now,
            commands::workspace::workspace_set_schedule,
            commands::workspace::workspace_set_schedule_paused,
            commands::workspace::set_scheduler_paused,
            commands::workspace::get_scheduler_paused,
            commands::workspace::workspace_preview_schedule,
            commands::workspace::workspace_host_timezone,
            commands::workspace::workspace_delete,
            commands::workspace::workspace_set_title,
            commands::workspace::workspace_mark_opened,
            commands::workspace::workspace_is_unread,
            commands::workspace::workspace_set_starred,
            commands::workspace_agents::workspace_get_agent,
            commands::workspace_agents::workspace_create_agent,
            commands::workspace_agents::workspace_update_agent,
            commands::workspace_agents::workspace_delete_agent,
            commands::workspace_agents::workspace_set_agent_enabled,
            commands::workspace_agents::workspace_agent_default_execution,
            commands::permissions::submit_permission_decision,
            commands::permissions::list_pending_permission_requests,
            commands::permissions::list_pending_permission_counts,
            commands::path_grants::submit_path_grant_decision,
            commands::path_grants::list_pending_path_grant_requests,
            commands::path_grants::list_pending_path_grant_counts,
            commands::network_access::submit_network_access_decision,
            commands::network_access::list_pending_network_access_requests,
            commands::network_access::list_pending_network_access_counts,
            commands::sandbox::get_sandbox_status,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Kill any live terminal sessions before the process exits, so PTY
            // child shells (and their reader/flusher threads) don't get
            // reparented to init and leak. The frontend's per-component
            // `terminal_close` only covers a graceful React unmount.
            if let tauri::RunEvent::Exit = event {
                tauri::async_runtime::block_on(assistant::usage::shutdown());
                app_handle.state::<AppState>().terminals.close_all();
            }
        });
}

/// First-run convenience: if the user has no provider connections yet,
/// registers a connection for each supported provider CLI found, so the app
/// is usable without a manual trip to Settings. The model is left empty so
/// the CLI uses its own configured default.
fn register_detected_providers(config_manager: &ConfigManager) {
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

async fn dispatch_cli_handoff(app: tauri::AppHandle, args: Vec<String>) {
    let state = app.state::<AppState>();
    let config = match state.config_manager.lock() {
        Ok(manager) => manager.get(),
        Err(error) => {
            tracing::warn!(%error, "CLI handoff config lock failed");
            return;
        }
    };
    let argv: Vec<String> = args.into_iter().skip(1).collect();
    let fresh_index = WorkspaceIndex::scan(&config);
    match cli::argv_request(&argv, &config, &fresh_index) {
        Ok(cli::LaunchRequest::Focus) => window_core::show_recent_window(&app),
        Ok(cli::LaunchRequest::Open(id)) => {
            dispatch_cli_open(&app, state.inner(), &fresh_index, id);
        }
        Ok(cli::LaunchRequest::New) => dispatch_cli_new(&app, state.inner()).await,
        Err(error) => tracing::warn!(message = %error.message, "CLI handoff rejected"),
    }
}

fn refresh_cli_locator(
    state: &AppState,
    fresh_index: &WorkspaceIndex,
    id: &str,
) -> Result<(), String> {
    if let Some(locator) = fresh_index.locator(id) {
        state
            .workspace_index
            .write()
            .map_err(|error| error.to_string())?
            .insert_locator(locator);
    }
    Ok(())
}

fn dispatch_cli_open(app: &tauri::AppHandle, state: &AppState, index: &WorkspaceIndex, id: String) {
    if let Err(error) = refresh_cli_locator(state, index, &id) {
        tracing::warn!(%error, "CLI handoff index lock failed");
        return;
    }
    if let Err(error) = window_core::open_window(app, window_core::Launch::Workspace(id)) {
        tracing::warn!(%error, "CLI handoff could not open window");
        window_core::show_recent_window(app);
    }
}

async fn dispatch_cli_new(app: &tauri::AppHandle, state: &AppState) {
    if let Err(error) = create_cli_new(app, state).await {
        tracing::warn!(%error, "CLI handoff could not open new workspace window");
        window_core::show_recent_window(app);
    }
}

async fn create_cli_new(app: &tauri::AppHandle, state: &AppState) -> Result<(), String> {
    wait_for_workspace_storage(state)
        .await
        .map_err(|error| format!("storage unavailable: {error}"))?;
    let id = commands::workspace::create_workspace(None, state)
        .await
        .map_err(|error| format!("could not create workspace: {error}"))?;
    window_core::open_window(app, window_core::Launch::Workspace(id))
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn wait_for_workspace_storage(state: &AppState) -> Result<(), String> {
    let mut ready = state.storage_ready.subscribe();
    loop {
        if let Some(result) = ready.borrow().clone() {
            return result;
        }
        ready.changed().await.map_err(|error| error.to_string())?;
    }
}

fn build_first_window(app: &tauri::AppHandle, launch: &cli::LaunchRequest) -> tauri::Result<()> {
    let mut config = app.config().app.windows[0].clone();
    let view = match launch {
        cli::LaunchRequest::Open(id) => {
            config.url = tauri::WebviewUrl::App(PathBuf::from(format!("/?workspace={id}")));
            let title = app
                .state::<AppState>()
                .resolve_workspace_roster(id)
                .map(|(workspace, _)| workspace.title)
                .unwrap_or_else(|_| "CLAI".to_owned());
            config.title = format!("{title} — CLAI");
            window_core::View::Workspace(id.clone())
        }
        _ => window_core::View::Other,
    };
    let registry = app.state::<window_core::WindowRegistry>();
    registry.register(&config.label, view);
    let window = match tauri::WebviewWindowBuilder::from_config(app, &config)?.build() {
        Ok(window) => window,
        Err(error) => {
            registry.remove(&config.label);
            return Err(error);
        }
    };
    if window.is_focused().unwrap_or(false) {
        registry.focused(window.label(), true);
    }
    Ok(())
}

async fn initialize_workspace_storage(state: &tauri::State<'_, AppState>) -> Result<(), String> {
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
        let mut config = config::workspace_config::WorkspaceConfig::new(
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
        config::workspace_config::save(&root, &config).map_err(|e| e.to_string())?;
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

/// Re-dispatches what restart recovery left pending in every open workspace.
/// Workspaces opened later are new, or resume on their next kick.
fn resume_open_workspaces(app: &tauri::AppHandle, state: &AppState) {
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
            app: app.clone(),
        };
        tauri::async_runtime::spawn(assistant::dispatcher::resume_workspace(deps));
    }
}

fn attach_workspace_db_result(
    state: &tauri::State<'_, AppState>,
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
