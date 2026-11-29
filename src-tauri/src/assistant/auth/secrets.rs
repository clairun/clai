#[cfg(not(test))]
use keyring::Entry;

// Reverse-DNS of clai.run. Renamed from com.juacker.clai.* on 2026-07-04
// WITHOUT a migration shim (pre-release, no external users): secrets stored
// under the old service names are simply orphaned and must be re-entered.
const SERVICE_NAME: &str = "run.clai.providers";
const MCP_SERVICE_NAME: &str = "run.clai.mcp";
/// References in this namespace are never looked up in a native keyring.
pub const PROVIDER_SESSION_PREFIX: &str = "provider-session::";

fn session_secrets() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static SECRETS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, String>>,
    > = std::sync::OnceLock::new();
    SECRETS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn session_key(service: &str, secret_ref: &str) -> String {
    format!("{service}::{secret_ref}")
}

pub fn provider_session_ref(secret_ref: &str) -> String {
    format!("{PROVIDER_SESSION_PREFIX}{secret_ref}")
}

pub fn is_provider_session_ref(secret_ref: &str) -> bool {
    secret_ref.starts_with(PROVIDER_SESSION_PREFIX)
}

/// Only Linux offers an explicit process-lifetime alternative for provider secrets.
pub fn provider_storage_error(error: &keyring::Error) -> String {
    #[cfg(target_os = "linux")]
    {
        if matches!(
            error,
            keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
        ) {
            let locked = error.to_string().to_ascii_lowercase().contains("lock");
            let code = if locked {
                "CREDENTIAL_STORE_LOCKED"
            } else {
                "CREDENTIAL_STORE_UNAVAILABLE"
            };
            let guidance = if locked {
                "Unlock your system keyring and retry, or choose 'Use for this app session' to enter the key until CLAI closes."
            } else {
                "Start or unlock a system keyring and retry, or choose 'Use for this app session' to enter the key until CLAI closes."
            };
            return format!("{code}: {guidance} ({error})");
        }
    }
    format!("Failed to store credential: {error}")
}

#[cfg(not(test))]
fn entry_for(service_name: &str, secret_ref: &str) -> Result<Entry, keyring::Error> {
    Entry::new(service_name, secret_ref)
}

/// Store a secret, transparently creating the Secret Service default
/// collection when it is missing (Linux only).
///
/// On live sessions, autologin setups, and fresh accounts, gnome-keyring may
/// be running with *no* keyring collection at all: PAM only creates and
/// unlocks the "login" collection during a password login. The Secret
/// Service then reports "no result found" for the `default` alias, and the
/// `keyring` crate cannot self-heal because its create path for the special
/// `default` target only re-reads the alias instead of creating a
/// collection. In that case we ask the Secret Service daemon to create a
/// collection with the `default` alias — the daemon shows its own password
/// dialog, so the user stays in control of the keyring password — and then
/// retry the write once.
#[cfg(not(test))]
fn set_password_creating_default_collection(
    entry: &Entry,
    secret: &str,
) -> Result<(), keyring::Error> {
    match entry.set_password(secret) {
        #[cfg(target_os = "linux")]
        Err(error) if is_missing_default_collection(&error) => {
            create_default_collection()?;
            entry.set_password(secret)
        }
        result => result,
    }
}

/// True when the keyring error means the Secret Service is reachable but has
/// no collection behind the `default` alias ("no result found").
#[cfg(target_os = "linux")]
#[cfg(not(test))]
fn is_missing_default_collection(error: &keyring::Error) -> bool {
    matches!(error, keyring::Error::NoStorageAccess(_))
        && error
            .to_string()
            .to_ascii_lowercase()
            .contains("no result found")
}

/// Create a Secret Service collection registered as the `default` alias.
///
/// The Secret Service daemon (gnome-keyring, KWallet, ...) owns the
/// creation: it prompts the user for the new keyring's password through its
/// own dialog, exactly as `secret-tool` or Seahorse would. Every libsecret
/// consumer resolves the same `default` alias afterwards, so the collection
/// created here is shared system-wide, not CLAI-specific.
#[cfg(target_os = "linux")]
#[cfg(not(test))]
fn create_default_collection() -> Result<(), keyring::Error> {
    use dbus_secret_service::{EncryptionType, Error as SsError, SecretService};

    let session = SecretService::connect(EncryptionType::Plain)
        .map_err(|error| keyring::Error::PlatformFailure(Box::new(error)))?;
    match session.create_collection("Default keyring", "default") {
        Ok(_) => Ok(()),
        // The user dismissed the daemon's "create keyring" password dialog.
        Err(SsError::Prompt) => Err(keyring::Error::NoStorageAccess(
            "no default keyring exists and the keyring creation dialog was dismissed. \
             Retry and choose a password, or create a default keyring with Seahorse \
             (\"Passwords and Keys\"). On autologin setups, enabling password login \
             lets the system create and unlock the keyring automatically."
                .into(),
        )),
        Err(error) => Err(keyring::Error::PlatformFailure(Box::new(error))),
    }
}

/// The keyring service one kind of CLAI secret lives under. Under
/// `cfg(test)` it reads and writes an in-process stand-in instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vault(&'static str);

impl Vault {
    pub const PROVIDERS: Self = Self(SERVICE_NAME);
    pub const MCP: Self = Self(MCP_SERVICE_NAME);

    #[cfg_attr(test, allow(clippy::unnecessary_wraps))]
    pub fn set(self, secret_ref: &str, secret: &str) -> Result<(), keyring::Error> {
        if self == Self::PROVIDERS && is_provider_session_ref(secret_ref) {
            session_secrets()
                .lock()
                .expect("session secret lock")
                .insert(session_key(self.0, secret_ref), secret.to_string());
            return Ok(());
        }
        #[cfg(test)]
        {
            test_vault::set(self.0, secret_ref, secret);
            Ok(())
        }
        #[cfg(not(test))]
        {
            let entry = entry_for(self.0, secret_ref)?;
            set_password_creating_default_collection(&entry, secret)
        }
    }

    #[cfg_attr(test, allow(clippy::unnecessary_wraps))]
    pub fn get(self, secret_ref: &str) -> Result<Option<String>, keyring::Error> {
        if self == Self::PROVIDERS && is_provider_session_ref(secret_ref) {
            return Ok(session_secrets()
                .lock()
                .expect("session secret lock")
                .get(&session_key(self.0, secret_ref))
                .cloned());
        }
        #[cfg(test)]
        {
            Ok(test_vault::get(self.0, secret_ref))
        }
        #[cfg(not(test))]
        {
            let entry = entry_for(self.0, secret_ref)?;
            match entry.get_password() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    #[cfg_attr(test, allow(clippy::unnecessary_wraps))]
    pub fn clear(self, secret_ref: &str) -> Result<(), keyring::Error> {
        if self == Self::PROVIDERS && is_provider_session_ref(secret_ref) {
            session_secrets()
                .lock()
                .expect("session secret lock")
                .remove(&session_key(self.0, secret_ref));
            return Ok(());
        }
        #[cfg(test)]
        {
            test_vault::clear(self.0, secret_ref);
            Ok(())
        }
        #[cfg(not(test))]
        {
            let entry = entry_for(self.0, secret_ref)?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(error),
            }
        }
    }
}

pub struct ProviderSecretStorage;

impl ProviderSecretStorage {
    pub fn set_secret(secret_ref: &str, secret: &str) -> Result<(), keyring::Error> {
        Vault::PROVIDERS.set(secret_ref, secret)
    }

    pub fn get_secret(secret_ref: &str) -> Result<Option<String>, keyring::Error> {
        Vault::PROVIDERS.get(secret_ref)
    }

    pub fn clear_secret(secret_ref: &str) -> Result<(), keyring::Error> {
        Vault::PROVIDERS.clear(secret_ref)
    }
}

pub struct McpSecretStorage;

impl McpSecretStorage {
    pub fn set_secret(secret_ref: &str, secret: &str) -> Result<(), keyring::Error> {
        Vault::MCP.set(secret_ref, secret)
    }

    pub fn get_secret(secret_ref: &str) -> Result<Option<String>, keyring::Error> {
        Vault::MCP.get(secret_ref)
    }

    pub fn clear_secret(secret_ref: &str) -> Result<(), keyring::Error> {
        Vault::MCP.clear(secret_ref)
    }
}

/// Last-4-char identification hint for a secret value, only when it is long
/// enough (>= 8 chars) that revealing 4 cannot leak most of it. Shared by
/// the MCP env/header secrets and provider API keys (design D12): computed
/// LIVE from the vault value — never persisted to disk.
pub fn secret_hint(value: &str) -> Option<String> {
    if value.chars().count() < 8 {
        return None;
    }
    let mut last4: Vec<char> = value.chars().rev().take(4).collect();
    last4.reverse();
    Some(last4.into_iter().collect())
}

/// In-process stand-in for the OS keyring, consulted by both secret stores
/// under `cfg(test)`. CI runners have no Secret Service, so key-dependent
/// command flows can be tested without the keyring.
#[cfg(test)]
mod test_vault {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    fn vault() -> &'static Mutex<HashMap<String, String>> {
        static VAULT: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        VAULT.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn key(service: &str, secret_ref: &str) -> String {
        format!("{service}::{secret_ref}")
    }

    pub(crate) fn set(service: &str, secret_ref: &str, value: &str) {
        vault()
            .lock()
            .expect("test vault lock")
            .insert(key(service, secret_ref), value.to_string());
    }

    pub(crate) fn get(service: &str, secret_ref: &str) -> Option<String> {
        vault()
            .lock()
            .expect("test vault lock")
            .get(&key(service, secret_ref))
            .cloned()
    }

    pub(crate) fn clear(service: &str, secret_ref: &str) {
        vault()
            .lock()
            .expect("test vault lock")
            .remove(&key(service, secret_ref));
    }
}

#[cfg(test)]
mod tests {
    use super::Vault;

    /// Stored secrets are found by these keyring service names, so renaming
    /// or swapping either one orphans every secret already saved under it.
    #[test]
    fn vaults_keep_their_keyring_service_names() {
        assert_eq!(Vault::PROVIDERS.0, "run.clai.providers");
        assert_eq!(Vault::MCP.0, "run.clai.mcp");
    }
}
