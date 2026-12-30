use serde::{Deserialize, Serialize};
use tauri::State;

use crate::assistant::auth::env_vars::EnvSecrets;
use crate::assistant::auth::{secret_hint, McpSecretStorage, Vault};
use crate::config::{ConfigManager, McpServerAuth, McpServerConfig, McpServerTransport};
use crate::core::methods::Core;
use crate::mcp::{client::McpDiscoveryStatus, icon, oauth};
use crate::AppState;

fn default_true() -> bool {
    true
}

/// Removes the given MCP server id from every agent that selected it: each
/// workspace's Main, and every definition in the shared agent library
/// (disabled refs included).
fn sweep_workspace_agent_mcp_ids(state: &AppState, server_id: &str) -> Result<(), String> {
    let locators = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locators_sorted();
    for locator in locators {
        // Atomic RMW + index refresh (see `AppState::update_workspace_config_at`);
        // unchanged configs are rewritten with identical content, which the
        // atomic save makes harmless — sweeps only run on rare rename/delete
        // actions.
        state.update_workspace_config_at(&locator.root_path, |config| {
            let mut changed = false;
            let now = chrono::Utc::now().timestamp_millis();
            if let Some(agent) = config.main_agent.as_mut() {
                changed = drop_mcp_ref(agent, server_id, now);
            }
            if changed {
                config.updated_at = now;
            }
            Ok(())
        })?;
    }

    let manager = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    manager
        .update(|config| {
            let now = chrono::Utc::now().timestamp_millis();
            for definition in &mut config.agent_definitions {
                if drop_mcp_ref(&mut definition.behavior, server_id, now) {
                    definition.revision += 1;
                }
            }
        })
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Drops one server from an agent's MCP selection. Returns whether it was there.
fn drop_mcp_ref(agent: &mut crate::config::WorkspaceAgent, server_id: &str, now: i64) -> bool {
    let before = agent.selected_mcp_servers.len();
    agent
        .selected_mcp_servers
        .retain(|mcp_ref| mcp_ref.id != server_id);
    if agent.selected_mcp_servers.len() == before {
        return false;
    }
    agent.touch(now);
    true
}

#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateMcpServerRequest {
    pub name: String,
    pub enabled: bool,
    pub transport: McpServerTransport,
    #[serde(default)]
    pub auth: McpServerAuthRequest,
}

#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateMcpServerRequest {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub transport: McpServerTransport,
    #[serde(default)]
    pub auth: McpServerAuthRequest,
}

#[derive(Debug, Clone, Deserialize, Default, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum McpServerAuthRequest {
    #[default]
    None,
    BearerToken {
        #[serde(default)]
        token: Option<String>,
    },
    #[serde(rename = "oauth")]
    OAuth {
        #[serde(default)]
        scopes: Vec<String>,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        client_metadata_url: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum McpServerAuthResponse {
    None,
    BearerToken {
        has_secret: bool,
    },
    #[serde(rename = "oauth")]
    OAuth {
        connected: bool,
        needs_login: bool,
        authorization_server_issuer: Option<String>,
        scopes: Vec<String>,
        client_id_configured: bool,
        client_secret_configured: bool,
        client_metadata_url: Option<String>,
        last_error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct McpEnvVarResponse {
    pub key: String,
    /// Plain value for non-secret entries; `None` for secrets (never leaked).
    pub value: Option<String>,
    pub secret: bool,
    /// Last-4 hint (e.g. `1234`) for a secret whose stored value is >= 8 chars,
    /// so the user can identify which secret is set. `None` otherwise.
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum McpServerTransportResponse {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<McpEnvVarResponse>,
    },
    Http {
        url: String,
        headers: Vec<McpEnvVarResponse>,
    },
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct McpServerResponse {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub transport: McpServerTransportResponse,
    pub auth: McpServerAuthResponse,
    pub created_at: String,
    pub updated_at: String,
    /// Advisory, non-blocking warning (e.g. stdio binary not found on save).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub discovery_status: Option<McpDiscoveryStatus>,
}

#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct StartMcpOAuthLoginRequest {
    #[serde(default)]
    pub server_id: Option<String>,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub url: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub client_metadata_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct McpOAuthStartResponse {
    pub login_id: String,
    pub server_id: String,
    pub authorization_url: String,
    pub expires_at: String,
}

impl McpServerResponse {
    fn from_config(server: McpServerConfig, discovery_status: Option<McpDiscoveryStatus>) -> Self {
        let server_id = server.id.clone();
        Self {
            id: server.id,
            name: server.name,
            enabled: server.enabled,
            transport: transport_to_response(&server.transport),
            auth: match server.auth {
                McpServerAuth::None => McpServerAuthResponse::None,
                McpServerAuth::BearerToken { secret_ref } => McpServerAuthResponse::BearerToken {
                    has_secret: McpSecretStorage::get_secret(&secret_ref)
                        .ok()
                        .flatten()
                        .map(|secret| !secret.trim().is_empty())
                        .unwrap_or(false),
                },
                McpServerAuth::OAuth {
                    credential_ref,
                    authorization_server_issuer,
                    client_id,
                    client_metadata_url,
                    scopes,
                } => {
                    let connected = oauth::has_stored_oauth_credentials(&credential_ref);
                    McpServerAuthResponse::OAuth {
                        connected,
                        needs_login: !connected,
                        authorization_server_issuer,
                        scopes,
                        client_id_configured: client_id.is_some(),
                        client_secret_configured: oauth::has_stored_oauth_client_secret(&server_id),
                        client_metadata_url,
                        last_error: None,
                    }
                }
            },
            created_at: server.created_at,
            updated_at: server.updated_at,
            warning: None,
            discovery_status,
        }
    }
}

/// Map a stored [`McpEnvVar`] to its response shape: plain value for
/// non-secrets; for secrets, a last-4 hint read live from the vault (never
/// the value, never the secret_ref).
fn env_var_response(var: &crate::config::McpEnvVar) -> McpEnvVarResponse {
    if !var.secret {
        return McpEnvVarResponse {
            key: var.key.clone(),
            value: var.value.clone(),
            secret: false,
            hint: None,
        };
    }
    let hint = var
        .secret_ref
        .as_deref()
        .and_then(|r| McpSecretStorage::get_secret(r).ok().flatten())
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| secret_hint(&v));
    McpEnvVarResponse {
        key: var.key.clone(),
        value: None,
        secret: true,
        hint,
    }
}

fn transport_to_response(transport: &McpServerTransport) -> McpServerTransportResponse {
    match transport {
        McpServerTransport::Stdio { command, args, env } => McpServerTransportResponse::Stdio {
            command: command.clone(),
            args: args.clone(),
            env: env.iter().map(env_var_response).collect(),
        },
        McpServerTransport::Http { url, headers } => McpServerTransportResponse::Http {
            url: url.clone(),
            headers: headers.iter().map(env_var_response).collect(),
        },
    }
}

/// Where a transport's secret env vars (stdio) or headers (HTTP) live.
fn transport_secrets(server_id: &str, transport: &McpServerTransport) -> EnvSecrets {
    let kind = match transport {
        McpServerTransport::Stdio { .. } => "env",
        McpServerTransport::Http { .. } => "header",
    };
    EnvSecrets::new(Vault::MCP, format!("mcp-server::{server_id}::{kind}"))
}

/// Moves the transport's secret env vars / headers into the vault; see
/// [`EnvSecrets::store`].
fn materialize_transport_secrets(
    server_id: &str,
    incoming: McpServerTransport,
    previous: Option<&McpServerTransport>,
) -> Result<McpServerTransport, String> {
    let secrets = transport_secrets(server_id, &incoming);
    match incoming {
        McpServerTransport::Stdio { command, args, env } => {
            let prev: &[crate::config::McpEnvVar] = match previous {
                Some(McpServerTransport::Stdio { env, .. }) => env,
                _ => &[],
            };
            Ok(McpServerTransport::Stdio {
                command,
                args,
                env: secrets.store(env, prev)?,
            })
        }
        McpServerTransport::Http { url, headers } => {
            let prev: &[crate::config::McpEnvVar] = match previous {
                Some(McpServerTransport::Http { headers, .. }) => headers,
                _ => &[],
            };
            Ok(McpServerTransport::Http {
                url,
                headers: secrets.store(headers, prev)?,
            })
        }
    }
}

fn transport_vars(transport: &McpServerTransport) -> &[crate::config::McpEnvVar] {
    match transport {
        McpServerTransport::Stdio { env, .. } => env,
        McpServerTransport::Http { headers, .. } => headers,
    }
}

/// Advisory (non-blocking) check that a stdio server's command is resolvable
/// on the same PATH the spawn will use. Returns a warning string if not.
fn stdio_binary_warning(transport: &McpServerTransport) -> Option<String> {
    let McpServerTransport::Stdio { command, .. } = transport else {
        return None;
    };
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let resolvable = if command.contains('/') || command.contains('\\') {
        std::path::Path::new(command).exists()
    } else {
        crate::providers::command_exists(command)
    };
    if resolvable {
        None
    } else {
        Some(format!(
            "`{}` was not found on PATH — the server may fail to start. Use the full path to the binary if it is installed.",
            command
        ))
    }
}

/// The parameters of a method that works on one server.
#[derive(Deserialize)]
pub struct OneServer {
    id: String,
}

/// The parameters of a method that works on one login in progress.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneLogin {
    login_id: String,
}

#[tauri::command]
pub fn get_mcp_servers(state: State<'_, AppState>) -> Result<Vec<McpServerResponse>, String> {
    let servers = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {e}"))?
        .get_mcp_servers();
    let statuses = state.mcp_discovery.borrow().clone();
    Ok(servers
        .into_iter()
        .map(|server| {
            let status = statuses.get(&server.id).copied();
            McpServerResponse::from_config(server, status)
        })
        .collect())
}

pub async fn start_oauth_login(
    core: Core,
    request: StartMcpOAuthLoginRequest,
) -> Result<McpOAuthStartResponse, String> {
    let name = request.name.trim().to_string();
    if name.is_empty() {
        return Err("MCP server name is required".to_string());
    }
    let url = validate_http_url(&request.url)?;
    if let Some(server_id) = request.server_id.as_deref() {
        let exists = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?
            .get_mcp_server(server_id)
            .is_some();
        if !exists {
            return Err(format!("MCP server not found: {}", server_id));
        }
    }

    let server_id = request
        .server_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let login_id = uuid::Uuid::new_v4().to_string();
    let scopes = sanitize_scopes(&request.scopes);
    let manual_client_id = non_empty_opt(request.client_id.as_deref()).map(str::to_string);
    let manual_client_secret = non_empty_opt(request.client_secret.as_deref()).map(str::to_string);
    let client_metadata_url = if manual_client_id.is_some() {
        non_empty_opt(request.client_metadata_url.as_deref()).map(str::to_string)
    } else {
        non_empty_opt(request.client_metadata_url.as_deref())
            .map(str::to_string)
            .or_else(|| Some(oauth::CLAI_CLIENT_METADATA_URL.to_string()))
    };

    let callback_listener = oauth::start_callback_listener().await?;
    let credential_ref = oauth::oauth_credential_ref(&server_id);
    let (authorization_session, expected_issuer) = match oauth::build_authorization_session(
        &url,
        credential_ref,
        &scopes,
        &callback_listener.redirect_uri,
        manual_client_id.as_deref(),
        manual_client_secret.as_deref(),
        client_metadata_url.as_deref(),
    )
    .await
    {
        Ok(session) => session,
        Err(error) => {
            callback_listener.cancellation_token.cancel();
            return Err(error);
        }
    };

    let authorization_url = authorization_session.get_authorization_url().to_string();
    let expires_at = (chrono::Utc::now()
        + chrono::Duration::seconds(oauth::OAUTH_LOGIN_TIMEOUT_SECS as i64))
    .to_rfc3339();
    let draft = oauth::PendingMcpOAuthDraft {
        existing_server_id: request.server_id,
        server_id: server_id.clone(),
        name,
        enabled: request.enabled,
        url,
        scopes,
        client_metadata_url,
        manual_client_secret,
    };
    let pending = oauth::PendingMcpOAuthSession {
        login_id: login_id.clone(),
        draft,
        expected_issuer,
        authorization_session,
        callback_listener,
    };
    core.state.pending_mcp_oauth.lock().await.insert(pending);

    Ok(McpOAuthStartResponse {
        login_id,
        server_id,
        authorization_url,
        expires_at,
    })
}

pub async fn finish_oauth_login(core: Core, params: OneLogin) -> Result<McpServerResponse, String> {
    let OneLogin { login_id } = params;
    let pending = core
        .state
        .pending_mcp_oauth
        .lock()
        .await
        .remove(&login_id)
        .ok_or_else(|| format!("OAuth login session not found: {}", login_id))?;

    let callback = match tokio::time::timeout(
        std::time::Duration::from_secs(oauth::OAUTH_LOGIN_TIMEOUT_SECS),
        pending.callback_listener.receiver,
    )
    .await
    {
        Ok(Ok(result)) => result?,
        Ok(Err(_)) => return Err("OAuth callback listener closed before completing".to_string()),
        Err(_) => {
            pending.callback_listener.cancellation_token.cancel();
            return Err("OAuth login timed out".to_string());
        }
    };
    pending.callback_listener.cancellation_token.cancel();

    oauth::exchange_authorization_code(&pending.authorization_session, &callback).await?;
    let (client_id, _) = pending
        .authorization_session
        .get_credentials()
        .await
        .map_err(|error| format!("Failed to read OAuth credentials after login: {}", error))?;

    if let Some(client_secret) = pending.draft.manual_client_secret.as_deref() {
        McpSecretStorage::set_secret(
            &oauth::oauth_client_secret_ref(&pending.draft.server_id),
            client_secret,
        )
        .map_err(|e| format!("Failed to store MCP OAuth client secret: {}", e))?;
    }

    let auth = McpServerAuth::OAuth {
        credential_ref: oauth::oauth_credential_ref(&pending.draft.server_id),
        authorization_server_issuer: pending.expected_issuer.clone(),
        client_id: Some(client_id),
        client_metadata_url: pending.draft.client_metadata_url.clone(),
        scopes: pending.draft.scopes.clone(),
    };

    let server = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;

        if let Some(existing_id) = pending.draft.existing_server_id.as_deref() {
            let existing = config_manager
                .get_mcp_server(existing_id)
                .ok_or_else(|| format!("MCP server not found: {}", existing_id))?;
            clear_auth_secret_if_replaced(&existing.id, &existing.auth, &auth)?;
            config_manager
                .update_mcp_server(existing_id, |server| {
                    server.name = pending.draft.name.clone();
                    server.enabled = pending.draft.enabled;
                    server.transport = McpServerTransport::Http {
                        url: pending.draft.url.clone(),
                        headers: Vec::new(),
                    };
                    server.auth = auth.clone();
                })
                .map_err(|e| format!("Failed to update MCP server: {}", e))?;
            config_manager
                .get_mcp_server(existing_id)
                .ok_or_else(|| "MCP server not found after OAuth update".to_string())?
        } else {
            let now = chrono::Utc::now().to_rfc3339();
            let server = McpServerConfig {
                id: pending.draft.server_id.clone(),
                name: pending.draft.name.clone(),
                enabled: pending.draft.enabled,
                transport: McpServerTransport::Http {
                    url: pending.draft.url.clone(),
                    headers: Vec::new(),
                },
                auth,
                created_at: now.clone(),
                updated_at: now,
            };
            config_manager
                .add_mcp_server(server.clone())
                .map_err(|e| format!("Failed to create MCP server: {}", e))?;
            server
        }
    };

    sync_mcp_client_manager(&core.state).await;
    Ok(McpServerResponse::from_config(server, None))
}

pub async fn cancel_oauth_login(core: Core, params: OneLogin) -> Result<(), String> {
    core.state
        .pending_mcp_oauth
        .lock()
        .await
        .cancel(&params.login_id);
    Ok(())
}

pub async fn disconnect_oauth(core: Core, params: OneServer) -> Result<McpServerResponse, String> {
    let OneServer { id } = params;
    let server = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        let existing = config_manager
            .get_mcp_server(&id)
            .ok_or_else(|| format!("MCP server not found: {}", id))?;
        if !matches!(existing.auth, McpServerAuth::OAuth { .. }) {
            return Err(format!("MCP server is not configured for OAuth: {}", id));
        }
        clear_auth_secret(&existing.id, &existing.auth)?;
        config_manager
            .update_mcp_server(&id, |server| {
                server.auth = McpServerAuth::None;
            })
            .map_err(|e| format!("Failed to disconnect MCP OAuth server: {}", e))?;
        config_manager
            .get_mcp_server(&id)
            .ok_or_else(|| "MCP server not found after disconnect".to_string())?
    };

    sync_mcp_client_manager(&core.state).await;
    Ok(McpServerResponse::from_config(server, None))
}

pub async fn create(
    core: Core,
    request: CreateMcpServerRequest,
) -> Result<McpServerResponse, String> {
    let server = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;

        let mut server = McpServerConfig::new(request.name, request.transport);
        server.enabled = request.enabled;
        server.auth = build_auth_for_new_server(&server.id, &request.auth)?;
        server.transport = materialize_transport_secrets(&server.id, server.transport, None)?;
        config_manager
            .add_mcp_server(server.clone())
            .map_err(|e| format!("Failed to create MCP server: {}", e))?;
        server
    };

    sync_mcp_client_manager(&core.state).await;

    let warning = stdio_binary_warning(&server.transport);
    let mut response = McpServerResponse::from_config(server, None);
    response.warning = warning;
    Ok(response)
}

pub async fn update(
    core: Core,
    request: UpdateMcpServerRequest,
) -> Result<McpServerResponse, String> {
    let server = update_server_config(
        &*core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?,
        &request,
    )?;

    // Workspace configs reference MCP servers by id, so a rename needs no
    // workspace sweep: display names are resolved from AppConfig at read
    // time.
    sync_mcp_client_manager(&core.state).await;

    let warning = stdio_binary_warning(&server.transport);
    let mut response = McpServerResponse::from_config(server, None);
    response.warning = warning;
    Ok(response)
}

/// The server's icon as a `data:` URL, or nothing when it has none to show. An
/// error means that is not known yet, so the window asks again later.
pub async fn server_icon(core: Core, params: OneServer) -> Result<Option<String>, String> {
    icon::server_icon(&icon::cache_dir(), &core.state.config_manager, &params.id).await
}

pub async fn delete(core: Core, params: OneServer) -> Result<(), String> {
    let OneServer { id } = params;
    // Drop the id from every workspace config so the deleted server does
    // not linger as a dangling ref.
    sweep_workspace_agent_mcp_ids(&core.state, &id)?;

    remove_server_config(
        &*core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?,
        &id,
    )?;
    icon::remove_cached(&icon::cache_dir(), &id);

    sync_mcp_client_manager(&core.state).await;

    Ok(())
}

fn update_server_config(
    config_manager: &ConfigManager,
    request: &UpdateMcpServerRequest,
) -> Result<McpServerConfig, String> {
    let existing = config_manager
        .get_mcp_server(&request.id)
        .ok_or_else(|| format!("MCP server not found: {}", request.id))?;
    let next_auth = build_auth_for_existing_server(&existing, &request.auth)?;
    let next_transport = materialize_transport_secrets(
        &request.id,
        request.transport.clone(),
        Some(&existing.transport),
    )?;

    config_manager
        .update_mcp_server(&request.id, |server| {
            server.name = request.name.clone();
            server.enabled = request.enabled;
            server.transport = next_transport.clone();
            server.auth = next_auth.clone();
        })
        .map_err(|e| format!("Failed to update MCP server: {}", e))?;
    transport_secrets(&existing.id, &existing.transport).clear_orphaned(
        transport_vars(&existing.transport),
        transport_vars(&next_transport),
    );

    config_manager
        .get_mcp_server(&request.id)
        .ok_or_else(|| "MCP server not found after update".to_string())
}

fn remove_server_config(config_manager: &ConfigManager, id: &str) -> Result<(), String> {
    if let Some(server) = config_manager.get_mcp_server(id) {
        clear_auth_secret(&server.id, &server.auth)?;
        transport_secrets(&server.id, &server.transport).clear(transport_vars(&server.transport));
    }

    let removed = config_manager
        .remove_mcp_server(id)
        .map_err(|e| format!("Failed to delete MCP server: {}", e))?;

    if !removed {
        return Err(format!("MCP server not found: {}", id));
    }
    Ok(())
}

async fn sync_mcp_client_manager(state: &AppState) {
    let config = match state.config_manager.lock() {
        Ok(config_manager) => config_manager.get(),
        Err(error) => {
            tracing::error!(error = %error, "Failed to lock config manager for MCP sync");
            return;
        }
    };

    let mut manager = state.mcp_client_manager.lock().await;
    manager.sync_from_config(&config);
}

fn build_auth_for_new_server(
    id: &str,
    auth: &McpServerAuthRequest,
) -> Result<McpServerAuth, String> {
    match auth {
        McpServerAuthRequest::None => Ok(McpServerAuth::None),
        McpServerAuthRequest::BearerToken { token } => {
            let token = token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "Bearer token is required for bearer_token auth".to_string())?;

            let secret_ref = format!("mcp-server::{}::bearer", id);
            McpSecretStorage::set_secret(&secret_ref, token)
                .map_err(|e| format!("Failed to store MCP server credential: {}", e))?;

            Ok(McpServerAuth::BearerToken { secret_ref })
        }
        McpServerAuthRequest::OAuth {
            scopes,
            client_id,
            client_secret,
            client_metadata_url,
        } => {
            if let Some(client_secret) = non_empty_opt(client_secret.as_deref()) {
                McpSecretStorage::set_secret(&oauth::oauth_client_secret_ref(id), client_secret)
                    .map_err(|e| format!("Failed to store MCP OAuth client secret: {}", e))?;
            }

            Ok(McpServerAuth::OAuth {
                credential_ref: oauth::oauth_credential_ref(id),
                authorization_server_issuer: None,
                client_id: non_empty_opt(client_id.as_deref()).map(str::to_string),
                client_metadata_url: non_empty_opt(client_metadata_url.as_deref())
                    .map(str::to_string)
                    .or_else(|| Some(oauth::CLAI_CLIENT_METADATA_URL.to_string())),
                scopes: sanitize_scopes(scopes),
            })
        }
    }
}

fn build_auth_for_existing_server(
    existing: &McpServerConfig,
    auth: &McpServerAuthRequest,
) -> Result<McpServerAuth, String> {
    match auth {
        McpServerAuthRequest::None => {
            clear_auth_secret(&existing.id, &existing.auth)?;
            Ok(McpServerAuth::None)
        }
        McpServerAuthRequest::BearerToken { token } => {
            let secret_ref = match &existing.auth {
                McpServerAuth::BearerToken { secret_ref } => secret_ref.clone(),
                _ => {
                    clear_auth_secret(&existing.id, &existing.auth)?;
                    format!("mcp-server::{}::bearer", existing.id)
                }
            };

            if let Some(token) = token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                McpSecretStorage::set_secret(&secret_ref, token)
                    .map_err(|e| format!("Failed to store MCP server credential: {}", e))?;
            } else if !matches!(existing.auth, McpServerAuth::BearerToken { .. }) {
                return Err("Bearer token is required when enabling bearer_token auth".to_string());
            }

            Ok(McpServerAuth::BearerToken { secret_ref })
        }
        McpServerAuthRequest::OAuth {
            scopes,
            client_id,
            client_secret,
            client_metadata_url,
        } => {
            if !matches!(existing.auth, McpServerAuth::OAuth { .. }) {
                clear_auth_secret(&existing.id, &existing.auth)?;
            }

            if let Some(client_secret) = non_empty_opt(client_secret.as_deref()) {
                McpSecretStorage::set_secret(
                    &oauth::oauth_client_secret_ref(&existing.id),
                    client_secret,
                )
                .map_err(|e| format!("Failed to store MCP OAuth client secret: {}", e))?;
            }

            let (
                credential_ref,
                authorization_server_issuer,
                existing_client_id,
                existing_metadata_url,
            ) = match &existing.auth {
                McpServerAuth::OAuth {
                    credential_ref,
                    authorization_server_issuer,
                    client_id,
                    client_metadata_url,
                    ..
                } => (
                    credential_ref.clone(),
                    authorization_server_issuer.clone(),
                    client_id.clone(),
                    client_metadata_url.clone(),
                ),
                _ => (oauth::oauth_credential_ref(&existing.id), None, None, None),
            };

            Ok(McpServerAuth::OAuth {
                credential_ref,
                authorization_server_issuer,
                client_id: non_empty_opt(client_id.as_deref())
                    .map(str::to_string)
                    .or(existing_client_id),
                client_metadata_url: non_empty_opt(client_metadata_url.as_deref())
                    .map(str::to_string)
                    .or(existing_metadata_url)
                    .or_else(|| Some(oauth::CLAI_CLIENT_METADATA_URL.to_string())),
                scopes: sanitize_scopes(scopes),
            })
        }
    }
}

fn clear_auth_secret(server_id: &str, auth: &McpServerAuth) -> Result<(), String> {
    match auth {
        McpServerAuth::None => Ok(()),
        McpServerAuth::BearerToken { secret_ref } => McpSecretStorage::clear_secret(secret_ref)
            .map_err(|e| format!("Failed to clear MCP server credential: {}", e)),
        McpServerAuth::OAuth { credential_ref, .. } => {
            oauth::clear_oauth_secrets(server_id, credential_ref)
        }
    }
}

fn clear_auth_secret_if_replaced(
    server_id: &str,
    old_auth: &McpServerAuth,
    new_auth: &McpServerAuth,
) -> Result<(), String> {
    match (old_auth, new_auth) {
        (
            McpServerAuth::OAuth {
                credential_ref: old_ref,
                ..
            },
            McpServerAuth::OAuth {
                credential_ref: new_ref,
                ..
            },
        ) if old_ref == new_ref => Ok(()),
        _ => clear_auth_secret(server_id, old_auth),
    }
}

fn non_empty_opt(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn sanitize_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .map(|scope| scope.trim())
        .filter(|scope| !scope.is_empty())
        .map(str::to_string)
        .collect()
}

fn validate_http_url(raw_url: &str) -> Result<String, String> {
    let url = raw_url.trim();
    if url.is_empty() {
        return Err("HTTP MCP server URL is required".to_string());
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid MCP server URL: {}", e))?;
    match parsed.scheme() {
        "http" | "https" => Ok(url.to_string()),
        scheme => Err(format!(
            "MCP OAuth requires an HTTP or HTTPS URL, got scheme `{}`",
            scheme
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use axum::routing::{get, post};
    use axum::{Json, Router};
    use reqwest::Url;
    use serde_json::{json, Value};

    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::commands::path_grants::approval_destination_tests::{Fixture, WORKSPACE_ID};
    use crate::config::workspace_config::McpRef;
    use crate::config::McpEnvVar;
    use crate::core::methods::tests::call;
    use crate::mcp::client::STATUS_TOOL;

    #[test]
    fn secret_hint_reveals_last4_only_when_long_enough() {
        assert_eq!(secret_hint("sk-verysecret1234"), Some("1234".to_string()));
        assert_eq!(secret_hint("abcdefgh"), Some("efgh".to_string())); // exactly 8
        assert_eq!(secret_hint("short"), None); // 5 < 8
        assert_eq!(secret_hint("1234567"), None); // 7 < 8
    }

    #[test]
    fn env_var_response_plain_carries_value_no_hint() {
        let r = env_var_response(&McpEnvVar {
            key: "LOG_LEVEL".into(),
            value: Some("debug".into()),
            secret_ref: None,
            secret: false,
        });
        assert_eq!(r.value.as_deref(), Some("debug"));
        assert!(!r.secret);
        assert!(r.hint.is_none());
    }

    /// The sweep is the only writer that walks every workspace, so it is also
    /// the only one that can leave the index describing a config it no longer
    /// matches. It must strip the server from every agent that referenced it,
    /// leave untouched agents alone, and publish the result to the index.
    #[test]
    fn sweep_removes_the_server_from_every_workspace_and_refreshes_the_index() {
        use crate::config::workspace_config::{self, McpRef, WorkspaceConfig};
        use crate::{AppConfig, ConfigManager, WorkspaceIndex};

        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("workspaces");
        let mut index = WorkspaceIndex::default();
        let mut roots = Vec::new();

        // The third workspace never referenced the server: the sweep must
        // walk past it untouched instead of stopping at the last match.
        for (n, id) in [
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333",
        ]
        .iter()
        .enumerate()
        {
            let root = parent.join(id);
            let agent_id = format!("agent-{}", n);
            let mut config =
                WorkspaceConfig::new(id.to_string(), format!("W{}", n), 1_000, agent_id);
            let agent = config.main_agent.as_mut().expect("main agent");
            agent.selected_mcp_servers = if n == 2 {
                vec![McpRef {
                    id: "keeper".to_string(),
                    disabled: false,
                }]
            } else {
                vec![
                    McpRef {
                        id: "doomed".to_string(),
                        disabled: n == 1, // disabled refs must be swept too
                    },
                    McpRef {
                        id: "keeper".to_string(),
                        disabled: false,
                    },
                ]
            };
            workspace_config::save(&root, &config).unwrap();
            index.insert_config(root.clone(), &config);
            roots.push(root);
        }

        let config_manager = ConfigManager::new_for_tests(
            AppConfig {
                workspace_dirs: vec![parent],
                ..AppConfig::default()
            },
            temp.path().join("config.json"),
        );
        let state = AppState::new_for_tests(config_manager, index).unwrap();

        sweep_workspace_agent_mcp_ids(&state, "doomed").unwrap();

        for (n, root) in roots.iter().enumerate() {
            let swept = workspace_config::load(root).unwrap();
            let refs = &swept.main_agent.expect("main agent").selected_mcp_servers;
            assert_eq!(
                refs.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                vec!["keeper"],
                "only the swept server is removed (workspace {})",
                n
            );
            let indexed = state
                .workspace_index
                .read()
                .unwrap()
                .locator(&swept.id)
                .expect("locator survives the sweep");
            assert_eq!(
                indexed.updated_at, swept.updated_at,
                "the index carries the config the sweep just saved (workspace {})",
                n
            );
            if n == 2 {
                assert_eq!(
                    swept.updated_at, 1_000,
                    "a workspace with nothing to sweep keeps its timestamp"
                );
            } else {
                assert!(
                    swept.updated_at > 1_000,
                    "the sweep bumped updated_at, so this is not the seed value"
                );
            }
        }
    }

    /// Secret env vars and headers go to the MCP vault service under the
    /// server's references, and update and delete remove the ones config no
    /// longer holds.
    #[test]
    fn transport_secrets_live_in_the_mcp_vault_until_dropped() {
        let stdio = server(
            "mcp-env-vault-stdio",
            stdio_transport(vec![secret("API_KEY", "env-secret")]),
        );
        let http = server(
            "mcp-env-vault-http",
            McpServerTransport::Http {
                url: "https://example.com/mcp".into(),
                headers: vec![secret("Authorization", "header-secret")],
            },
        );
        let env_ref = "mcp-server::mcp-env-vault-stdio::env::API_KEY";
        let header_ref = "mcp-server::mcp-env-vault-http::header::Authorization";
        let stored = |secret_ref: &str| McpSecretStorage::get_secret(secret_ref).unwrap();
        assert_eq!(
            transport_vars(&stdio.transport)[0].secret_ref.as_deref(),
            Some(env_ref)
        );
        assert_eq!(
            transport_vars(&http.transport)[0].secret_ref.as_deref(),
            Some(header_ref)
        );
        assert_eq!(stored(env_ref).as_deref(), Some("env-secret"));
        assert_eq!(stored(header_ref).as_deref(), Some("header-secret"));

        let dir = tempfile::tempdir().unwrap();
        let config_manager = config_with(
            vec![stdio.clone(), http.clone()],
            dir.path().join("config.json"),
        );
        update_server_config(&config_manager, &drop_env_request(&stdio)).unwrap();
        assert_eq!(stored(env_ref), None);

        remove_server_config(&config_manager, &http.id).unwrap();
        assert_eq!(stored(header_ref), None);
    }

    /// Update clears dropped secrets only once config no longer references
    /// them: a failed save leaves a server whose secrets still resolve.
    #[test]
    fn update_clears_dropped_secrets_only_after_saving() {
        let stdio = server(
            "mcp-env-unsaved",
            stdio_transport(vec![secret("API_KEY", "env-secret")]),
        );
        let env_ref = "mcp-server::mcp-env-unsaved::env::API_KEY";
        let dir = tempfile::tempdir().unwrap();

        // Config cannot be saved where its directory does not exist.
        let unsaveable = config_with(
            vec![stdio.clone()],
            dir.path().join("missing").join("config.json"),
        );
        assert!(update_server_config(&unsaveable, &drop_env_request(&stdio)).is_err());
        assert_eq!(
            McpSecretStorage::get_secret(env_ref).unwrap().as_deref(),
            Some("env-secret")
        );
        McpSecretStorage::clear_secret(env_ref).unwrap();
    }

    fn secret(key: &str, value: &str) -> McpEnvVar {
        McpEnvVar {
            key: key.to_string(),
            value: Some(value.to_string()),
            secret_ref: None,
            secret: true,
        }
    }

    fn stdio_transport(env: Vec<McpEnvVar>) -> McpServerTransport {
        McpServerTransport::Stdio {
            command: "uvx".into(),
            args: vec![],
            env,
        }
    }

    /// A server whose secret values are already stored in the vault.
    fn server(id: &str, transport: McpServerTransport) -> McpServerConfig {
        McpServerConfig {
            id: id.to_string(),
            name: id.to_string(),
            enabled: true,
            transport: materialize_transport_secrets(id, transport, None).unwrap(),
            auth: McpServerAuth::None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn config_with(
        mcp_servers: Vec<McpServerConfig>,
        config_path: std::path::PathBuf,
    ) -> ConfigManager {
        let config = crate::AppConfig {
            mcp_servers,
            ..Default::default()
        };
        ConfigManager::new_for_tests(config, config_path)
    }

    fn drop_env_request(server: &McpServerConfig) -> UpdateMcpServerRequest {
        UpdateMcpServerRequest {
            id: server.id.clone(),
            name: server.name.clone(),
            enabled: true,
            transport: stdio_transport(vec![]),
            auth: McpServerAuthRequest::None,
        }
    }

    #[test]
    fn stdio_binary_warning_flags_missing_command() {
        let t = McpServerTransport::Stdio {
            command: "clai-definitely-not-a-real-binary-xyz".into(),
            args: vec![],
            env: vec![],
        };
        assert!(stdio_binary_warning(&t).is_some());
        // http transport never warns
        let h = McpServerTransport::Http {
            url: "https://x/mcp".into(),
            headers: vec![],
        };
        assert!(stdio_binary_warning(&h).is_none());
    }

    fn core(fixture: &Fixture) -> Core {
        Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        }
    }

    /// The saved servers, as the window is told about them.
    fn saved(core: &Core) -> Value {
        let servers = core.state.config_manager.lock().unwrap().get_mcp_servers();
        let response = |server| McpServerResponse::from_config(server, None);
        json!(servers.into_iter().map(response).collect::<Vec<_>>())
    }

    /// The token the next connection to this server would use.
    async fn live_token(core: &Core, id: &str) -> Option<String> {
        let manager = core.state.mcp_client_manager.lock().await;
        manager.bearer_token_for_server(id).unwrap()
    }

    /// Whether connections still take a token for this server. Its stored
    /// token is gone by then, so this puts one back while it looks.
    async fn still_uses_a_token(core: &Core, id: &str) -> bool {
        let secret_ref = format!("mcp-server::{id}::bearer");
        McpSecretStorage::set_secret(&secret_ref, "token-2").unwrap();
        let token = live_token(core, id).await;
        McpSecretStorage::clear_secret(&secret_ref).unwrap();
        token.is_some()
    }

    #[tokio::test]
    async fn the_window_manages_mcp_servers_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);

        let request = json!({
            "name": "Docs",
            "enabled": true,
            "transport": {
                "type": "http",
                "url": "https://example.test/mcp",
                "headers": [{ "key": "X-Key", "value": "header-1234", "secret": true }],
            },
            "auth": { "type": "bearer_token", "token": "token-1" },
        });
        let created = call(&core, "create_mcp_server", json!({ "request": request }))
            .await
            .unwrap();
        assert_eq!(created["name"], "Docs");
        assert_eq!(
            created["transport"]["headers"],
            json!([{ "key": "X-Key", "value": null, "secret": true, "hint": "1234" }])
        );
        assert_eq!(
            created["auth"],
            json!({ "type": "bearer_token", "has_secret": true })
        );
        assert_eq!(saved(&core), json!([created]));
        let id = created["id"].as_str().unwrap();
        assert_eq!(live_token(&core, id).await.as_deref(), Some("token-1"));

        let absent = fixture._temp.path().join("absent");
        let request = json!({
            "id": id,
            "name": "Local docs",
            "enabled": false,
            "transport": { "type": "stdio", "command": absent },
        });
        let mut updated = call(&core, "update_mcp_server", json!({ "request": request }))
            .await
            .unwrap();
        let warning = updated.as_object_mut().unwrap().remove("warning").unwrap();
        assert!(warning.as_str().unwrap().contains("was not found on PATH"));
        assert_eq!(updated["name"], "Local docs");
        assert_eq!(updated["enabled"], false);
        assert_eq!(updated["auth"], json!({ "type": "none" }));
        assert_eq!(saved(&core), json!([updated]));
        assert!(!still_uses_a_token(&core, id).await);

        // A local program has no site to take an icon from.
        assert_eq!(
            call(&core, "get_mcp_server_icon", json!({ "id": id })).await,
            Ok(Value::Null)
        );
        assert_eq!(
            call(&core, "get_mcp_server_catalog", json!({})).await,
            Ok(json!(oauth::catalog_entries()))
        );
    }

    #[tokio::test]
    async fn deleting_an_mcp_server_takes_it_from_agents_and_connections() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        // An id that cannot name a file: deleting the server looks for no
        // cached icon in the user's real cache folder.
        let id = "docs to delete";
        let secret_ref = format!("mcp-server::{id}::bearer");
        McpSecretStorage::set_secret(&secret_ref, "token-1").unwrap();
        let docs = McpServerConfig {
            auth: McpServerAuth::BearerToken {
                secret_ref: secret_ref.clone(),
            },
            ..server(id, stdio_transport(vec![]))
        };
        core.state
            .config_manager
            .lock()
            .unwrap()
            .add_mcp_server(docs)
            .unwrap();
        sync_mcp_client_manager(&core.state).await;
        assert_eq!(live_token(&core, id).await.as_deref(), Some("token-1"));
        core.state
            .update_workspace_config(WORKSPACE_ID, |config| {
                config.main_agent.as_mut().unwrap().selected_mcp_servers = vec![McpRef {
                    id: id.into(),
                    disabled: false,
                }];
                Ok(())
            })
            .unwrap();

        let deleted = call(&core, "delete_mcp_server", json!({ "id": id })).await;

        assert_eq!(deleted, Ok(Value::Null));
        assert_eq!(saved(&core), json!([]));
        let main = fixture.config().main_agent.unwrap();
        assert!(main.selected_mcp_servers.is_empty());
        assert_eq!(McpSecretStorage::get_secret(&secret_ref).unwrap(), None);
        assert!(!still_uses_a_token(&core, id).await);
    }

    #[tokio::test]
    async fn mcp_server_methods_refuse_what_they_cannot_save() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let transport = json!({ "type": "http", "url": "https://example.test/mcp" });
        let without_token = json!({
            "name": "Docs", "enabled": true, "transport": transport,
            "auth": { "type": "bearer_token" },
        });
        let unknown = json!({
            "id": "gone", "name": "Docs", "enabled": true, "transport": transport,
        });
        for (method, params, error) in [
            (
                "create_mcp_server",
                json!({ "request": without_token }),
                "Bearer token is required for bearer_token auth",
            ),
            (
                "update_mcp_server",
                json!({ "request": unknown }),
                "MCP server not found: gone",
            ),
            (
                "delete_mcp_server",
                json!({ "id": "gone" }),
                "MCP server not found: gone",
            ),
            (
                "get_mcp_server_icon",
                json!({ "id": "gone" }),
                "MCP server not found: gone",
            ),
        ] {
            assert_eq!(
                call(&core, method, params).await,
                Err(json!(error)),
                "{method}"
            );
        }
        assert_eq!(saved(&core), json!([]));
    }

    /// A loopback site that is both an MCP server's address and where users
    /// log in to it. It serves no MCP, so connecting to it always fails.
    async fn spawn_login_site() -> String {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let metadata = json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "client_id_metadata_document_supported": true,
        });
        let token = json!({ "access_token": "access-1", "token_type": "Bearer" });
        let router = Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || async move { Json(metadata) }),
            )
            .route("/token", post(move || async move { Json(token) }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        origin
    }

    /// Plays the user's browser: agrees to the login and goes back to CLAI.
    /// Returns what CLAI asked the login page for.
    async fn agree_in_browser(started: &Value) -> HashMap<String, String> {
        let page = Url::parse(started["authorizationUrl"].as_str().unwrap()).unwrap();
        let asked: HashMap<String, String> = page.query_pairs().into_owned().collect();
        let answer = [("code", "code-1"), ("state", asked["state"].as_str())];
        let back = Url::parse_with_params(&asked["redirect_uri"], answer).unwrap();
        let shown = tokio::time::timeout(Duration::from_secs(10), reqwest::get(back))
            .await
            .expect("CLAI answers the browser")
            .unwrap();
        assert!(shown.status().is_success());
        asked
    }

    /// Finishes a login whose browser part is over, so it has nothing to wait for.
    async fn finish_login(core: &Core, login: Value) -> Result<Value, Value> {
        let finish = call(core, "finish_mcp_oauth_login", login);
        tokio::time::timeout(Duration::from_secs(10), finish)
            .await
            .expect("no wait for the browser")
    }

    /// What connecting to this server comes to: null when connections do not
    /// know it, "needs_login" when it takes a login that is not stored, and
    /// "disconnected" when the site was reached but serves no MCP.
    async fn connection_status(core: &Core, id: &str) -> Value {
        let mut manager = core.state.mcp_client_manager.lock().await;
        let report = manager
            .execute_tool(&[id.to_string()], STATUS_TOOL, json!({}))
            .await
            .unwrap();
        report["servers"][0]["status"].clone()
    }

    #[tokio::test]
    async fn the_window_logs_an_mcp_server_in_and_out_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let url = format!("{}/mcp", spawn_login_site().await);

        let request = json!({
            "serverId": null,
            "name": " Docs ",
            "url": url,
            "scopes": ["read", " "],
            "clientId": "client-1",
            "clientSecret": "client-secret-1",
            "clientMetadataUrl": null,
        });
        let started = call(
            &core,
            "start_mcp_oauth_login",
            json!({ "request": request }),
        )
        .await
        .unwrap();
        let expires_at = started["expiresAt"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(expires_at).unwrap() > chrono::Utc::now());
        assert_eq!(saved(&core), json!([]));
        let asked = agree_in_browser(&started).await;
        assert_eq!(asked["client_id"], "client-1");
        assert_eq!(asked["scope"], "read");

        let login = json!({ "loginId": started["loginId"] });
        let connected = finish_login(&core, login.clone()).await.unwrap();
        assert_eq!(connected["id"], started["serverId"]);
        assert_eq!(connected["name"], "Docs");
        assert_eq!(connected["enabled"], true);
        assert_eq!(
            connected["transport"],
            json!({ "type": "http", "url": url, "headers": [] })
        );
        assert_eq!(connected["auth"]["connected"], true);
        assert_eq!(connected["auth"]["scopes"], json!(["read"]));
        assert_eq!(connected["auth"]["client_secret_configured"], true);
        assert_eq!(saved(&core), json!([connected]));
        let id = connected["id"].as_str().unwrap();
        assert_eq!(connection_status(&core, id).await, "disconnected");
        // A login is finished once.
        assert_eq!(
            finish_login(&core, login).await,
            Err(json!(format!(
                "OAuth login session not found: {}",
                started["loginId"].as_str().unwrap()
            )))
        );

        let disconnected = call(&core, "disconnect_mcp_oauth", json!({ "id": id }))
            .await
            .unwrap();
        assert_eq!(disconnected["auth"], json!({ "type": "none" }));
        assert_eq!(saved(&core), json!([disconnected]));
        for secret_ref in [
            oauth::oauth_credential_ref(id),
            oauth::oauth_client_secret_ref(id),
        ] {
            assert_eq!(McpSecretStorage::get_secret(&secret_ref).unwrap(), None);
        }
        // Connections no longer ask for the login that was removed.
        assert_eq!(connection_status(&core, id).await, "disconnected");

        // Logging in again updates the server.
        let request = json!({ "serverId": id, "name": "Docs 2", "enabled": false, "url": url });
        let started = call(
            &core,
            "start_mcp_oauth_login",
            json!({ "request": request }),
        )
        .await
        .unwrap();
        assert_eq!(started["serverId"], id);
        let asked = agree_in_browser(&started).await;
        assert_eq!(asked["client_id"], oauth::CLAI_CLIENT_METADATA_URL);
        let login = json!({ "loginId": started["loginId"] });
        let again = finish_login(&core, login).await.unwrap();
        assert_eq!(again["id"], id);
        assert_eq!(again["name"], "Docs 2");
        assert_eq!(again["enabled"], false);
        assert_eq!(again["auth"]["connected"], true);
        assert_eq!(again["auth"]["client_secret_configured"], false);
        assert_eq!(saved(&core), json!([again]));
    }

    #[tokio::test]
    async fn a_cancelled_mcp_login_cannot_be_finished() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let request = json!({ "name": "Docs", "url": spawn_login_site().await });
        let started = call(
            &core,
            "start_mcp_oauth_login",
            json!({ "request": request }),
        )
        .await
        .unwrap();
        let login = json!({ "loginId": started["loginId"] });

        // Cancelling what is already gone is no error.
        for _ in 0..2 {
            let cancelled = call(&core, "cancel_mcp_oauth_login", login.clone()).await;
            assert_eq!(cancelled, Ok(Value::Null));
        }

        assert_eq!(
            finish_login(&core, login).await,
            Err(json!(format!(
                "OAuth login session not found: {}",
                started["loginId"].as_str().unwrap()
            )))
        );
        assert_eq!(saved(&core), json!([]));
    }

    #[tokio::test]
    async fn mcp_login_methods_refuse_what_they_cannot_log_in_or_out() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let local = server("local-tools", stdio_transport(vec![]));
        core.state
            .config_manager
            .lock()
            .unwrap()
            .add_mcp_server(local)
            .unwrap();
        let before = saved(&core);
        let start = |server_id: Option<&str>, name: &str, url: &str| json!({ "request": { "serverId": server_id, "name": name, "url": url } });
        for (method, params, error) in [
            (
                "start_mcp_oauth_login",
                start(None, " ", ""),
                "MCP server name is required",
            ),
            (
                "start_mcp_oauth_login",
                start(Some("gone"), "Docs", " "),
                "HTTP MCP server URL is required",
            ),
            (
                "start_mcp_oauth_login",
                start(None, "Docs", "not a url"),
                "Invalid MCP server URL: relative URL without a base",
            ),
            (
                "start_mcp_oauth_login",
                start(None, "Docs", "ftp://127.0.0.1/mcp"),
                "MCP OAuth requires an HTTP or HTTPS URL, got scheme `ftp`",
            ),
            (
                "start_mcp_oauth_login",
                start(Some("gone"), "Docs", "http://127.0.0.1:1/mcp"),
                "MCP server not found: gone",
            ),
            (
                "finish_mcp_oauth_login",
                json!({ "loginId": "gone" }),
                "OAuth login session not found: gone",
            ),
            (
                "disconnect_mcp_oauth",
                json!({ "id": "gone" }),
                "MCP server not found: gone",
            ),
            (
                "disconnect_mcp_oauth",
                json!({ "id": "local-tools" }),
                "MCP server is not configured for OAuth: local-tools",
            ),
        ] {
            assert_eq!(
                call(&core, method, params).await,
                Err(json!(error)),
                "{method}"
            );
        }
        assert_eq!(saved(&core), before);
    }
}
