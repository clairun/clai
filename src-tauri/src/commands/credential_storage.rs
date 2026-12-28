//! Settings: where CLAI saves credentials, where each one is stored, and
//! moving them to the store the current mode saves to.
//!
//! The keyring cannot be listed, so the credentials are the refs the app
//! config names (provider keys and env secrets, MCP env and header
//! secrets, bearer tokens, OAuth tokens and client secrets), plus any ref the
//! credentials file still holds.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::assistant::auth::secrets::{
    self, CredentialStorageMode, KeyringState, Location, MoveOutcome, Store, Vault,
};
use crate::config::{ClaiConfig, McpEnvVar, McpServerAuth, McpServerTransport};
use crate::core::methods::Core;
use crate::mcp::oauth::oauth_client_secret_ref;
use crate::{AppState, ConfigManager};

/// One stored credential, named for the user; never its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct StoredCredential {
    /// What it belongs to, e.g. `Provider "OpenAI"`.
    pub owner: String,
    /// Which of the owner's credentials, e.g. `API key`.
    pub label: String,
    /// Where it is stored; absent when it could not be looked up.
    pub location: Option<Location>,
    /// Why it could not be looked up.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CredentialCounts {
    pub keyring: u32,
    pub file: u32,
    pub unreadable: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CredentialStorageStatus {
    pub mode: CredentialStorageMode,
    /// The store the mode saves to: the target of a move.
    pub target: Location,
    pub keyring: KeyringState,
    pub file_path: String,
    /// Stored credentials and those that could not be looked up.
    pub credentials: Vec<StoredCredential>,
    pub counts: CredentialCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CredentialMoveResult {
    pub owner: String,
    pub label: String,
    #[serde(flatten)]
    pub outcome: MoveOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CredentialMoveReport {
    pub target: Location,
    /// Credentials now in the target, old copy removed or not.
    pub moved: u32,
    /// Credentials left where they were.
    pub failed: u32,
    /// Every credential the move changed or could not move.
    pub results: Vec<CredentialMoveResult>,
}

/// A credential the config names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KnownCredential {
    vault: Vault,
    secret_ref: String,
    owner: String,
    label: String,
}

fn inventory(config: &ClaiConfig, store: &Store) -> Result<Vec<KnownCredential>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut known = Vec::new();
    let mut add = |vault, secret_ref: &str, owner: &str, label: String| {
        if !seen.insert((vault, secret_ref.to_string())) {
            return;
        }
        known.push(KnownCredential {
            vault,
            secret_ref: secret_ref.to_string(),
            owner: owner.to_string(),
            label,
        });
    };
    let secret_vars = |vars: &[McpEnvVar]| -> Vec<(String, String)> {
        vars.iter()
            .filter_map(|var| Some((var.secret_ref.clone()?, var.key.clone())))
            .collect()
    };
    for connection in &config.provider_connections {
        let owner = format!("Provider \"{}\"", connection.name);
        add(
            Vault::PROVIDERS,
            &connection.secret_ref,
            &owner,
            "API key".into(),
        );
        for (secret_ref, key) in secret_vars(&connection.env) {
            add(
                Vault::PROVIDERS,
                &secret_ref,
                &owner,
                format!("Environment variable {key}"),
            );
        }
    }
    for server in &config.mcp_servers {
        let owner = format!("MCP server \"{}\"", server.name);
        let (vars, kind) = match &server.transport {
            McpServerTransport::Stdio { env, .. } => (env, "Environment variable"),
            McpServerTransport::Http { headers, .. } => (headers, "Header"),
        };
        for (secret_ref, key) in secret_vars(vars) {
            add(Vault::MCP, &secret_ref, &owner, format!("{kind} {key}"));
        }
        match &server.auth {
            McpServerAuth::None => {}
            McpServerAuth::BearerToken { secret_ref } => {
                add(Vault::MCP, secret_ref, &owner, "Bearer token".into());
            }
            McpServerAuth::OAuth { credential_ref, .. } => {
                add(Vault::MCP, credential_ref, &owner, "OAuth sign-in".into());
                let client_secret = oauth_client_secret_ref(&server.id);
                add(
                    Vault::MCP,
                    &client_secret,
                    &owner,
                    "OAuth client secret".into(),
                );
            }
        }
    }
    for (vault, secret_ref) in store.file_refs().map_err(|error| error.to_string())? {
        add(
            vault,
            &secret_ref,
            "No longer configured",
            secret_ref.clone(),
        );
    }
    Ok(known)
}

fn status(known: Vec<KnownCredential>, store: &Store) -> CredentialStorageStatus {
    let (mode, keyring, file_path) = store.storage_overview();
    let mut counts = CredentialCounts::default();
    let credentials = known
        .into_iter()
        .filter_map(|known| {
            let (location, error) = match store.credential_location(known.vault, &known.secret_ref)
            {
                Ok(None) => return None,
                Ok(Some(location)) => (Some(location), None),
                Err(error) => (None, Some(error.to_string())),
            };
            match location {
                Some(Location::Keyring) => counts.keyring += 1,
                Some(Location::File) => counts.file += 1,
                None => counts.unreadable += 1,
            }
            Some(StoredCredential {
                owner: known.owner,
                label: known.label,
                location,
                error,
            })
        })
        .collect();
    CredentialStorageStatus {
        mode,
        target: mode.target(),
        keyring,
        file_path: file_path.display().to_string(),
        credentials,
        counts,
    }
}

fn move_all(config: &ClaiConfig, store: &Store) -> Result<CredentialMoveReport, String> {
    let known = inventory(config, store)?;
    let target = store.mode().target();
    let mut report = CredentialMoveReport {
        target,
        moved: 0,
        failed: 0,
        results: Vec::new(),
    };
    for credential in known {
        let outcome = store.move_credential(credential.vault, &credential.secret_ref, target);
        match outcome {
            MoveOutcome::Unchanged => continue,
            MoveOutcome::Moved | MoveOutcome::MovedOldCopyKept { .. } => report.moved += 1,
            MoveOutcome::Failed { .. } => report.failed += 1,
            MoveOutcome::Cleared => {}
        }
        report.results.push(CredentialMoveResult {
            owner: credential.owner,
            label: credential.label,
            outcome,
        });
    }
    Ok(report)
}

fn current_config(state: &AppState) -> Result<ClaiConfig, String> {
    Ok(state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {e}"))?
        .get())
}

/// Keyring lookups can block on D-Bus or an unlock prompt.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("Credential storage task failed: {error}"))
}

/// The mode, the keyring's state, the file's path, and where each stored
/// credential is. Never returns a secret.
pub async fn storage_status(core: Core) -> Result<CredentialStorageStatus, String> {
    let config = current_config(&core.state)?;
    blocking(move || {
        let store = secrets::store();
        Ok(status(inventory(&config, store)?, store))
    })
    .await?
}

#[derive(Deserialize)]
pub struct SetMode {
    mode: CredentialStorageMode,
}

/// Saves the mode for new credentials and returns the status. Moves
/// nothing: credentials already stored stay readable where they are.
pub async fn set_mode(
    core: Core,
    SetMode { mode }: SetMode,
) -> Result<CredentialStorageStatus, String> {
    let store = secrets::store();
    let known = {
        let manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {e}"))?;
        change_mode(&manager, store, mode)?
    };
    blocking(move || status(known, store)).await
}

fn change_mode(
    manager: &ConfigManager,
    store: &Store,
    mode: CredentialStorageMode,
) -> Result<Vec<KnownCredential>, String> {
    let known = inventory(&manager.get(), store)?;
    manager
        .update(|config| config.credential_storage = mode)
        .map_err(|e| format!("Failed to save the credential storage mode: {e}"))?;
    store.set_mode(secrets::resolve(mode, None));
    Ok(known)
}

/// Moves every credential to the store the current mode saves to, each
/// written, read back and compared before its old copy is deleted.
pub async fn move_credentials(core: Core) -> Result<CredentialMoveReport, String> {
    let config = current_config(&core.state)?;
    blocking(move || move_all(&config, secrets::store())).await?
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::assistant::auth::{McpSecretStorage, ProviderSecretStorage};
    use crate::assistant::host_tests::TestHost;
    use crate::assistant::types::{AuthMode, ProviderConnection};
    use crate::commands::path_grants::approval_destination_tests::Fixture;
    use crate::config::McpServerConfig;
    use crate::core::methods::tests::call;

    fn secret_var(key: &str, secret_ref: &str) -> McpEnvVar {
        McpEnvVar {
            key: key.into(),
            value: None,
            secret_ref: Some(secret_ref.into()),
            secret: true,
        }
    }

    fn plain_var(key: &str) -> McpEnvVar {
        McpEnvVar {
            key: key.into(),
            value: Some("plain".into()),
            secret_ref: None,
            secret: false,
        }
    }

    fn server(id: &str, transport: McpServerTransport, auth: McpServerAuth) -> McpServerConfig {
        McpServerConfig {
            id: id.into(),
            name: id.to_uppercase(),
            enabled: true,
            transport,
            auth,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn config(prefix: &str) -> ClaiConfig {
        ClaiConfig {
            provider_connections: vec![ProviderConnection {
                id: format!("{prefix}-conn"),
                name: "OpenAI".into(),
                protocol_id: "openai".into(),
                provider_id: "openai".into(),
                auth_mode: AuthMode::DeveloperApiKey,
                base_url: None,
                secret_ref: format!("{prefix}::api-key"),
                model_id: "m".into(),
                thinking_level: None,
                account_label: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                env: vec![
                    secret_var("TOKEN", &format!("{prefix}::env")),
                    plain_var("MODE"),
                ],
            }],
            mcp_servers: vec![
                server(
                    &format!("{prefix}-stdio"),
                    McpServerTransport::Stdio {
                        command: "x".into(),
                        args: Vec::new(),
                        env: vec![secret_var("KEY", &format!("{prefix}::mcp-env"))],
                    },
                    McpServerAuth::BearerToken {
                        secret_ref: format!("{prefix}::bearer"),
                    },
                ),
                server(
                    &format!("{prefix}-http"),
                    McpServerTransport::Http {
                        url: "https://mcp.example.com".into(),
                        headers: vec![secret_var("X-Key", &format!("{prefix}::header"))],
                    },
                    McpServerAuth::OAuth {
                        credential_ref: format!("{prefix}::oauth"),
                        authorization_server_issuer: None,
                        client_id: None,
                        client_metadata_url: None,
                        scopes: Vec::new(),
                    },
                ),
            ],
            ..ClaiConfig::default()
        }
    }

    #[test]
    fn the_inventory_names_every_configured_secret_ref() {
        let found: Vec<_> = inventory(&config("inv"), secrets::store())
            .unwrap()
            .into_iter()
            .map(|known| (known.vault, known.secret_ref, known.label))
            .collect();
        let expected = [
            (Vault::PROVIDERS, "inv::api-key".to_string(), "API key"),
            (
                Vault::PROVIDERS,
                "inv::env".into(),
                "Environment variable TOKEN",
            ),
            (
                Vault::MCP,
                "inv::mcp-env".into(),
                "Environment variable KEY",
            ),
            (Vault::MCP, "inv::bearer".into(), "Bearer token"),
            (Vault::MCP, "inv::header".into(), "Header X-Key"),
            (Vault::MCP, "inv::oauth".into(), "OAuth sign-in"),
            (
                Vault::MCP,
                oauth_client_secret_ref("inv-http"),
                "OAuth client secret",
            ),
        ];
        assert_eq!(
            found,
            expected
                .into_iter()
                .map(|(vault, secret_ref, label)| (vault, secret_ref, label.to_string()))
                .collect::<Vec<_>>()
        );
    }

    /// The status lists stored credentials by name and location, counts
    /// them, and carries no secret value.
    #[test]
    fn the_status_reports_locations_without_values() {
        let config = config("status");
        ProviderSecretStorage::set_secret("status::api-key", "sk-status-value").unwrap();
        McpSecretStorage::set_secret("status::bearer", "bearer-status-value").unwrap();

        let store = secrets::store();
        let status = status(inventory(&config, store).unwrap(), store);
        assert_eq!(status.mode, CredentialStorageMode::Auto);
        assert_eq!(status.target, Location::Keyring);
        assert_eq!(status.keyring, KeyringState::Available);
        assert_eq!(
            status.credentials,
            vec![
                StoredCredential {
                    owner: "Provider \"OpenAI\"".into(),
                    label: "API key".into(),
                    location: Some(Location::Keyring),
                    error: None,
                },
                StoredCredential {
                    owner: "MCP server \"STATUS-STDIO\"".into(),
                    label: "Bearer token".into(),
                    location: Some(Location::Keyring),
                    error: None,
                },
            ]
        );
        assert_eq!(
            status.counts,
            CredentialCounts {
                keyring: 2,
                file: 0,
                unreadable: 0
            }
        );
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("status-value"), "{json}");
        assert!(
            json.contains("\"keyring\":{\"state\":\"available\"}"),
            "{json}"
        );

        ProviderSecretStorage::clear_secret("status::api-key").unwrap();
        McpSecretStorage::clear_secret("status::bearer").unwrap();
    }

    /// With every credential already in the keyring, Automatic's move
    /// changes nothing and reports nothing.
    #[test]
    fn a_move_to_where_everything_is_reports_nothing() {
        let config = config("move");
        ProviderSecretStorage::set_secret("move::api-key", "sk-move").unwrap();
        let report = move_all(&config, secrets::store()).unwrap();
        assert_eq!(report.target, Location::Keyring);
        assert_eq!((report.moved, report.failed), (0, 0));
        assert!(report.results.is_empty());
        assert_eq!(
            ProviderSecretStorage::get_secret("move::api-key")
                .unwrap()
                .as_deref(),
            Some("sk-move")
        );
        ProviderSecretStorage::clear_secret("move::api-key").unwrap();
    }

    #[test]
    fn failed_mode_persistence_preserves_the_active_and_saved_mode() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::for_tests(home.path().join("credentials"));
        let path = home.path().join("config.json");
        let manager = ConfigManager::new_for_tests(ClaiConfig::default(), path.clone());
        manager.save().unwrap();
        let before = std::fs::read(&path).unwrap();
        let temp = path.with_extension("json.tmp");
        std::fs::create_dir(&temp).unwrap();
        assert!(change_mode(&manager, &store, CredentialStorageMode::File).is_err());
        assert_eq!(store.mode(), CredentialStorageMode::Auto);
        assert_eq!(
            manager.get().credential_storage,
            CredentialStorageMode::Auto
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir(temp).unwrap();
        manager.save().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn status_counts_the_orphan_file_credential_that_move_processes() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("credentials");
        let store = Store::for_tests(dir);
        store.set_mode(CredentialStorageMode::File);
        store
            .set("run.clai.providers", "orphan", "synthetic")
            .unwrap();
        store.set_mode(CredentialStorageMode::Auto);
        let config = ClaiConfig::default();
        let before = status(inventory(&config, &store).unwrap(), &store);
        assert_eq!(before.counts.file, 1);
        assert_eq!(before.credentials[0].owner, "No longer configured");
        let report = move_all(&config, &store).unwrap();
        assert_eq!(report.moved, before.counts.file);
        assert_eq!(report.results[0].label, before.credentials[0].label);
        assert_eq!(
            store
                .credential_location(Vault::PROVIDERS, "orphan")
                .unwrap(),
            Some(Location::Keyring)
        );
    }

    /// In tests `secrets::store()` is an in-memory keyring. Every test shares
    /// it, so this one sets only the mode it already has.
    #[tokio::test]
    async fn the_window_reaches_credential_storage_by_method_name() {
        let fixture = Fixture::new();
        let core = Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        };
        let saved_mode = || current_config(&core.state).unwrap().credential_storage;
        fixture
            .state
            .config_manager
            .lock()
            .unwrap()
            .update(|config| config.credential_storage = CredentialStorageMode::File)
            .unwrap();

        let status = call(&core, "credential_storage_status", json!({}))
            .await
            .expect("status");
        assert_eq!(status["target"], "keyring");
        assert_eq!(status["credentials"], json!([]));
        assert_eq!(saved_mode(), CredentialStorageMode::File);

        let set = json!({ "mode": "auto" });
        assert_eq!(
            call(&core, "credential_storage_set_mode", set).await,
            Ok(status)
        );
        assert_eq!(saved_mode(), CredentialStorageMode::Auto);

        assert_eq!(
            call(&core, "credential_storage_move", json!({})).await,
            Ok(json!({ "target": "keyring", "moved": 0, "failed": 0, "results": [] }))
        );
    }

    #[test]
    fn move_results_serialise_flat() {
        let result = CredentialMoveResult {
            owner: "Provider \"A\"".into(),
            label: "API key".into(),
            outcome: MoveOutcome::Failed {
                reason: "locked".into(),
            },
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({
                "owner": "Provider \"A\"",
                "label": "API key",
                "outcome": "failed",
                "reason": "locked"
            })
        );
    }
}
