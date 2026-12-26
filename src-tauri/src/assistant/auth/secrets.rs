//! Where CLAI keeps secrets: the system keyring, or the CLAI credentials
//! file on machines without one, chosen by one global storage mode.
//!
//! Callers see [`Vault`] only and never branch on where a secret lives.
//! Reads and deletes do not depend on the mode: a file entry is
//! authoritative for its ref, otherwise the keyring is read. Saves follow
//! the mode ([`Store::set`]).

mod file_store;
mod system_keyring;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use file_store::{FileEntry, FileStore};
use system_keyring::{KeyringBackend, KeyringFailure};

// Reverse-DNS of clai.run. Renamed from com.juacker.clai.* on 2026-07-04
// WITHOUT a migration shim (pre-release, no external users): secrets stored
// under the old service names are simply orphaned and must be re-entered.
const SERVICE_NAME: &str = "run.clai.providers";
const MCP_SERVICE_NAME: &str = "run.clai.mcp";

/// Where new credentials are saved: one global setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "bindings.ts")]
pub enum CredentialStorageMode {
    /// The keyring; the file only when no keyring is available.
    #[default]
    Auto,
    /// The keyring only; no keyring is an error.
    Keyring,
    /// The file only; saves never touch the keyring.
    File,
}

impl CredentialStorageMode {
    fn to_raw(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Keyring => 1,
            Self::File => 2,
        }
    }

    fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Keyring,
            2 => Self::File,
            _ => Self::Auto,
        }
    }

    /// The store this mode saves to, and so the target of a move.
    pub fn target(self) -> Location {
        match self {
            Self::Auto | Self::Keyring => Location::Keyring,
            Self::File => Location::File,
        }
    }
}

/// The mode in effect: the configured one unless the process overrides it.
/// The desktop does not.
pub fn resolve(
    configured: CredentialStorageMode,
    override_mode: Option<CredentialStorageMode>,
) -> CredentialStorageMode {
    override_mode.unwrap_or(configured)
}

/// Leaves this process without a keyring: nothing is read from, saved to or
/// deleted in the user's. For a run nobody attends, on a profile of its own.
#[cfg(target_os = "linux")]
pub fn without_keyring() {
    store().no_keyring.store(true, Ordering::Relaxed);
}

/// Sets the mode for every later save. The app calls this from its config
/// at startup and on change; this module never reads the config.
pub fn set_mode(mode: CredentialStorageMode) {
    store().set_mode(mode);
}

/// Where one secret is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "bindings.ts")]
pub enum Location {
    Keyring,
    File,
}

/// Why a secret operation failed. Never carries a secret or file content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// The keyring refused or failed; the message says what to do.
    Keyring(String),
    /// The mode is keyring-only and this machine has no keyring.
    KeyringOnlyUnavailable { reason: String },
    /// The credentials file could not be used; the path is named.
    File { path: PathBuf, problem: String },
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keyring(message) => f.write_str(message),
            Self::KeyringOnlyUnavailable { reason } => write!(
                f,
                "No system keyring is available ({reason}) and credential storage is set to \
                 \"System keyring only\". Start a keyring service, or choose \"Automatic\" or \
                 \"CLAI credentials file\" in Settings."
            ),
            Self::File { path, problem } => {
                write!(f, "The CLAI credentials file {} {problem}.", path.display())
            }
        }
    }
}

impl std::error::Error for SecretError {}

impl From<KeyringFailure> for SecretError {
    fn from(failure: KeyringFailure) -> Self {
        match failure {
            KeyringFailure::Failed(message) => Self::Keyring(message),
            KeyringFailure::Unavailable(reason) => Self::KeyringOnlyUnavailable { reason },
        }
    }
}

/// Whether a keyring can be used, for the status shown in Settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(tag = "state", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum KeyringState {
    Available,
    /// No keyring on this machine: saves in Automatic go to the file.
    Unavailable {
        reason: String,
    },
    /// A keyring exists but could not be checked.
    Error {
        message: String,
    },
}

/// What a move did to one credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(tag = "outcome", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum MoveOutcome {
    /// Written to the target, read back equal, removed from the source.
    Moved,
    /// Moved and verified, but the source copy could not be removed. Reads
    /// stay correct: both copies hold the same value.
    MovedOldCopyKept { reason: String },
    /// A credential deleted while the keyring was unreachable: its keyring
    /// copy is now deleted too.
    Cleared,
    /// Already in the target, or stored nowhere.
    Unchanged,
    /// Left where it was, still readable.
    Failed { reason: String },
}

/// Both stores and the policy over them.
pub(crate) struct Store {
    keyring: Arc<dyn KeyringBackend>,
    file: FileStore,
    mode: AtomicU8,
    no_keyring: AtomicBool,
    mutation: Mutex<()>,
}

impl Store {
    pub(crate) fn new(keyring: Arc<dyn KeyringBackend>, file: FileStore) -> Self {
        Self {
            keyring,
            file,
            mutation: Mutex::new(()),
            mode: AtomicU8::new(CredentialStorageMode::Auto.to_raw()),
            no_keyring: AtomicBool::new(false),
        }
    }

    fn keyring(&self) -> &dyn KeyringBackend {
        if self.no_keyring.load(Ordering::Relaxed) {
            &system_keyring::NoKeyring
        } else {
            self.keyring.as_ref()
        }
    }

    pub(crate) fn mode(&self) -> CredentialStorageMode {
        CredentialStorageMode::from_raw(self.mode.load(Ordering::Relaxed))
    }

    pub(crate) fn set_mode(&self, mode: CredentialStorageMode) {
        self.mode.store(mode.to_raw(), Ordering::Relaxed);
    }

    pub(crate) fn set(
        &self,
        service: &str,
        secret_ref: &str,
        secret: &str,
    ) -> Result<(), SecretError> {
        let _guard = self.lock_mutation();
        let mode = self.mode();
        if mode == CredentialStorageMode::File {
            return self.file.put(service, secret_ref, Some(secret));
        }
        let fallback = |failure| match failure {
            KeyringFailure::Unavailable(_) if mode == CredentialStorageMode::Auto => {
                self.file.put(service, secret_ref, Some(secret))
            }
            failure => Err(SecretError::from(failure)),
        };
        // Make either side of removing the file entry expose the previous value.
        // Even a directory sync failure after unlink leaves that value readable.
        match self.file.entry(service, secret_ref)? {
            FileEntry::Live(previous) => {
                if let Err(failure) = self.keyring().set(service, secret_ref, &previous) {
                    return fallback(failure);
                }
                let stored = self
                    .keyring()
                    .get(service, secret_ref)
                    .map_err(|failure| SecretError::Keyring(failure_reason(failure)))?;
                if stored.as_ref() != Some(&previous) {
                    return Err(SecretError::Keyring(MISMATCH.into()));
                }
                self.file.remove(service, secret_ref)?;
            }
            FileEntry::Tombstone => {
                if let Err(failure) = self.keyring().delete(service, secret_ref) {
                    return fallback(failure);
                }
                self.file.remove(service, secret_ref)?;
            }
            FileEntry::Absent => {}
        }
        match self.keyring().set(service, secret_ref, secret) {
            Ok(()) => Ok(()),
            Err(failure) => fallback(failure),
        }
    }

    fn lock_mutation(&self) -> std::sync::MutexGuard<'_, ()> {
        self.mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self, service: &str, secret_ref: &str) -> Result<Option<String>, SecretError> {
        match self.file.entry(service, secret_ref)? {
            FileEntry::Live(secret) => Ok(Some(secret)),
            FileEntry::Tombstone => Ok(None),
            FileEntry::Absent => match self.keyring().get(service, secret_ref) {
                Ok(secret) => Ok(secret),
                Err(KeyringFailure::Unavailable(_)) => Ok(None),
                Err(failure) => Err(failure.into()),
            },
        }
    }

    /// Deletes from both stores. A keyring that cannot be reached leaves a
    /// tombstone, so its copy cannot reappear when it comes back.
    fn clear(&self, service: &str, secret_ref: &str) -> Result<(), SecretError> {
        let _guard = self.lock_mutation();
        match self.keyring().delete(service, secret_ref) {
            Ok(()) => self.file.remove(service, secret_ref),
            Err(KeyringFailure::Unavailable(_)) => self.file.put(service, secret_ref, None),
            Err(failure) => {
                if let FileEntry::Live(_) = self.file.entry(service, secret_ref)? {
                    self.file.put(service, secret_ref, None)?;
                }
                Err(failure.into())
            }
        }
    }

    fn location(&self, service: &str, secret_ref: &str) -> Result<Option<Location>, SecretError> {
        Ok(match self.file.entry(service, secret_ref)? {
            FileEntry::Live(_) => Some(Location::File),
            FileEntry::Tombstone => None,
            FileEntry::Absent => match self.keyring().get(service, secret_ref) {
                Ok(secret) => secret.map(|_| Location::Keyring),
                Err(KeyringFailure::Unavailable(_)) => None,
                Err(failure) => return Err(failure.into()),
            },
        })
    }

    fn keyring_state(&self) -> KeyringState {
        match self.keyring().availability() {
            Ok(()) => KeyringState::Available,
            Err(KeyringFailure::Unavailable(reason)) => KeyringState::Unavailable { reason },
            Err(KeyringFailure::Failed(message)) => KeyringState::Error { message },
        }
    }

    /// Moves one credential to `target`: write, read back and compare,
    /// then delete from the source. A failure leaves the credential where
    /// it was and readable.
    fn move_one(&self, service: &str, secret_ref: &str, target: Location) -> MoveOutcome {
        let _guard = self.lock_mutation();
        let failed = |reason: String| MoveOutcome::Failed { reason };
        let entry = match self.file.entry(service, secret_ref) {
            Ok(entry) => entry,
            Err(error) => return failed(error.to_string()),
        };
        match (entry, target) {
            (FileEntry::Tombstone, _) => match self.keyring().delete(service, secret_ref) {
                Ok(()) => match self.file.remove(service, secret_ref) {
                    Ok(()) => MoveOutcome::Cleared,
                    Err(error) => failed(error.to_string()),
                },
                Err(failure) => failed(failure_reason(failure)),
            },
            (FileEntry::Live(secret), Location::Keyring) => {
                if let Err(failure) = self.keyring().set(service, secret_ref, &secret) {
                    return failed(failure_reason(failure));
                }
                match self.keyring().get(service, secret_ref) {
                    Ok(Some(stored)) if stored == secret => {}
                    Ok(_) => return failed(MISMATCH.to_string()),
                    Err(failure) => return failed(failure_reason(failure)),
                }
                match self.file.remove(service, secret_ref) {
                    Ok(()) => MoveOutcome::Moved,
                    Err(error) => MoveOutcome::MovedOldCopyKept {
                        reason: error.to_string(),
                    },
                }
            }
            (FileEntry::Absent, Location::File) => {
                let secret = match self.keyring().get(service, secret_ref) {
                    Ok(Some(secret)) => secret,
                    Ok(None) => return MoveOutcome::Unchanged,
                    Err(failure) => return failed(failure_reason(failure)),
                };
                if let Err(error) = self.file.put(service, secret_ref, Some(&secret)) {
                    return failed(error.to_string());
                }
                match self.file.entry(service, secret_ref) {
                    Ok(FileEntry::Live(stored)) if stored == secret => {}
                    // The file entry would shadow the keyring copy: drop it.
                    _ => {
                        let _ = self.file.remove(service, secret_ref);
                        return failed(MISMATCH.to_string());
                    }
                }
                match self.keyring().delete(service, secret_ref) {
                    Ok(()) => MoveOutcome::Moved,
                    Err(failure) => MoveOutcome::MovedOldCopyKept {
                        reason: failure_reason(failure),
                    },
                }
            }
            (FileEntry::Live(_), Location::File) | (FileEntry::Absent, Location::Keyring) => {
                MoveOutcome::Unchanged
            }
        }
    }
}

const MISMATCH: &str = "the copy read back differs from the original; it stays where it was";

fn failure_reason(failure: KeyringFailure) -> String {
    match failure {
        KeyringFailure::Unavailable(reason) => format!("no system keyring is available ({reason})"),
        KeyringFailure::Failed(message) => message,
    }
}

pub(crate) fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(|| {
        #[cfg(not(test))]
        {
            let dir = crate::paths::clai_home()
                .join(crate::assistant::sandbox::filesystem::CREDENTIALS_DIR);
            Store::new(Arc::new(system_keyring::SystemKeyring), FileStore::new(dir))
        }
        // Tests never reach the real keyring or the user's file: an
        // in-memory keyring, and a file under a per-process temp path that
        // stays absent while the fake keyring succeeds.
        #[cfg(test)]
        {
            let dir =
                std::env::temp_dir().join(format!("clai-test-credentials-{}", std::process::id()));
            Store::new(
                Arc::new(system_keyring::fake::FakeKeyring::default()),
                FileStore::new(dir),
            )
        }
    })
}

/// The service a kind of CLAI secret lives under, in the keyring and in
/// the credentials file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Vault(&'static str);

impl Vault {
    pub const PROVIDERS: Self = Self(SERVICE_NAME);
    pub const MCP: Self = Self(MCP_SERVICE_NAME);

    pub fn set(self, secret_ref: &str, secret: &str) -> Result<(), SecretError> {
        store().set(self.0, secret_ref, secret)
    }

    pub fn get(self, secret_ref: &str) -> Result<Option<String>, SecretError> {
        store().get(self.0, secret_ref)
    }

    pub fn clear(self, secret_ref: &str) -> Result<(), SecretError> {
        store().clear(self.0, secret_ref)
    }

    fn from_service(service: &str) -> Option<Self> {
        [Self::PROVIDERS, Self::MCP]
            .into_iter()
            .find(|vault| vault.0 == service)
    }
}

impl Store {
    pub(crate) fn file_refs(&self) -> Result<Vec<(Vault, String)>, SecretError> {
        Ok(self
            .file
            .refs()?
            .into_iter()
            .filter_map(|(service, secret_ref)| Some((Vault::from_service(&service)?, secret_ref)))
            .collect())
    }

    pub(crate) fn storage_overview(&self) -> (CredentialStorageMode, KeyringState, PathBuf) {
        (self.mode(), self.keyring_state(), self.file.path())
    }

    pub(crate) fn credential_location(
        &self,
        vault: Vault,
        secret_ref: &str,
    ) -> Result<Option<Location>, SecretError> {
        self.location(vault.0, secret_ref)
    }

    pub(crate) fn move_credential(
        &self,
        vault: Vault,
        secret_ref: &str,
        target: Location,
    ) -> MoveOutcome {
        self.move_one(vault.0, secret_ref, target)
    }

    #[cfg(test)]
    pub(crate) fn for_tests(dir: PathBuf) -> Self {
        Self::new(
            Arc::new(system_keyring::fake::FakeKeyring::default()),
            FileStore::new(dir),
        )
    }
}

pub struct ProviderSecretStorage;

impl ProviderSecretStorage {
    pub fn set_secret(secret_ref: &str, secret: &str) -> Result<(), SecretError> {
        Vault::PROVIDERS.set(secret_ref, secret)
    }

    pub fn get_secret(secret_ref: &str) -> Result<Option<String>, SecretError> {
        Vault::PROVIDERS.get(secret_ref)
    }

    pub fn clear_secret(secret_ref: &str) -> Result<(), SecretError> {
        Vault::PROVIDERS.clear(secret_ref)
    }
}

pub struct McpSecretStorage;

impl McpSecretStorage {
    pub fn set_secret(secret_ref: &str, secret: &str) -> Result<(), SecretError> {
        Vault::MCP.set(secret_ref, secret)
    }

    pub fn get_secret(secret_ref: &str) -> Result<Option<String>, SecretError> {
        Vault::MCP.get(secret_ref)
    }

    pub fn clear_secret(secret_ref: &str) -> Result<(), SecretError> {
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

#[cfg(test)]
mod tests {
    use super::system_keyring::fake::{FakeKeyring, Op};
    use super::*;
    use CredentialStorageMode::{Auto, File, Keyring};

    const SVC: &str = SERVICE_NAME;

    fn fixture() -> (tempfile::TempDir, Arc<FakeKeyring>, Store) {
        let home = tempfile::tempdir().unwrap();
        let keyring = Arc::new(FakeKeyring::default());
        let store = Store::new(
            keyring.clone(),
            FileStore::new(home.path().join("credentials")),
        );
        (home, keyring, store)
    }

    fn unavailable() -> KeyringFailure {
        KeyringFailure::Unavailable("no session bus".into())
    }

    fn locked() -> KeyringFailure {
        KeyringFailure::Failed("The system keyring is locked.".into())
    }

    const ALL: &[Op] = &[Op::Set, Op::Get, Op::Delete, Op::Availability];

    /// A process without a keyring never asks the one the user has, even
    /// for a secret only that one holds.
    #[test]
    fn a_process_without_a_keyring_never_asks_it() {
        let (_home, keyring, store) = fixture();
        keyring.insert(SVC, "ref", "everyday-secret");
        assert_eq!(
            store.get(SVC, "ref").unwrap().as_deref(),
            Some("everyday-secret")
        );
        store.no_keyring.store(true, Ordering::Relaxed);
        // Any call that still reached it would fail.
        keyring.fail(ALL, &locked());

        assert_eq!(store.get(SVC, "ref").unwrap(), None);
        assert_eq!(store.location(SVC, "ref").unwrap(), None);
        assert!(matches!(
            store.keyring_state(),
            KeyringState::Unavailable { .. }
        ));
        let moved = store.move_one(SVC, "ref", Location::File);
        let not_used = |reason: &str| reason.contains("not used by this process");
        assert!(
            matches!(&moved, MoveOutcome::Failed { reason } if not_used(reason)),
            "{moved:?}"
        );
        store.set(SVC, "new", "secret").unwrap();
        store.clear(SVC, "ref").unwrap();

        keyring.heal();
        assert_eq!(keyring.peek(SVC, "ref").as_deref(), Some("everyday-secret"));
        assert_eq!(keyring.peek(SVC, "new"), None);
        assert_eq!(store.get(SVC, "new").unwrap().as_deref(), Some("secret"));
    }

    /// Stored secrets are found by these keyring service names, so renaming
    /// or swapping either one orphans every secret already saved under it.
    #[test]
    fn vaults_keep_their_keyring_service_names() {
        assert_eq!(Vault::PROVIDERS.0, "run.clai.providers");
        assert_eq!(Vault::MCP.0, "run.clai.mcp");
    }

    #[test]
    fn the_configured_mode_holds_unless_overridden() {
        assert_eq!(CredentialStorageMode::default(), Auto);
        for mode in [Auto, Keyring, File] {
            assert_eq!(resolve(mode, None), mode);
            assert_eq!(resolve(Auto, Some(mode)), mode);
            assert_eq!(CredentialStorageMode::from_raw(mode.to_raw()), mode);
        }
    }

    /// Automatic with a working keyring behaves as before: keyring only,
    /// no file, existing keyring entries read as they are.
    #[test]
    fn a_working_keyring_creates_no_file() {
        let (_home, keyring, store) = fixture();
        keyring.insert(SVC, "existing", "old-secret");
        assert_eq!(
            store.get(SVC, "existing").unwrap().as_deref(),
            Some("old-secret")
        );
        store.set(SVC, "new", "new-secret").unwrap();
        assert_eq!(keyring.peek(SVC, "new").as_deref(), Some("new-secret"));
        store.clear(SVC, "existing").unwrap();
        assert_eq!(keyring.peek(SVC, "existing"), None);
        assert!(!store.file.path().exists());
        assert!(!store.file.path().parent().unwrap().exists());
    }

    #[test]
    fn automatic_uses_the_file_only_without_a_keyring() {
        let (_home, keyring, store) = fixture();
        keyring.fail(ALL, &unavailable());
        store.set(SVC, "ref", "secret").unwrap();
        assert_eq!(
            store.file.entry(SVC, "ref").unwrap(),
            FileEntry::Live("secret".into())
        );
        assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), Some("secret"));
        assert_eq!(store.location(SVC, "ref").unwrap(), Some(Location::File));
        assert_eq!(keyring.peek(SVC, "ref"), None);
    }

    #[test]
    fn a_refusing_keyring_writes_nothing() {
        for mode in [Auto, Keyring] {
            let (_home, keyring, store) = fixture();
            store.set_mode(mode);
            keyring.fail(ALL, &locked());
            assert_eq!(
                store.set(SVC, "ref", "secret"),
                Err(SecretError::Keyring("The system keyring is locked.".into()))
            );
            assert!(store.get(SVC, "ref").is_err());
            assert!(store.location(SVC, "ref").is_err());
            assert!(store.clear(SVC, "ref").is_err());
            assert!(!store.file.path().exists(), "{mode:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_inconclusive_session_bus_connection_never_enables_file_fallback() {
        use system_keyring::{classify_linux, probe_connection, BusProbe};
        let (_home, keyring, store) = fixture();
        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Disconnected",
        ] {
            let failure = classify_linux(
                keyring::Error::PlatformFailure("unreachable".into()),
                || probe_connection(Err(dbus::Error::new_custom(name, "synthetic failure"))),
            );
            keyring.fail(&[Op::Set], &failure);
            assert!(store.set(SVC, "ref", "synthetic").is_err());
            assert!(!store.file.path().exists());
            keyring.heal();
        }
        let absent = classify_linux(
            keyring::Error::PlatformFailure("unreachable".into()),
            || BusProbe::NoProvider,
        );
        keyring.fail(&[Op::Set], &absent);
        store.set(SVC, "ref", "synthetic").unwrap();
        assert_eq!(store.location(SVC, "ref").unwrap(), Some(Location::File));
    }

    #[test]
    fn keyring_only_never_writes_a_secret_to_the_file() {
        let (_home, keyring, store) = fixture();
        store.set_mode(Keyring);
        keyring.fail(&[Op::Set], &unavailable());
        let error = store.set(SVC, "ref", "secret").unwrap_err();
        assert_eq!(
            error,
            SecretError::KeyringOnlyUnavailable {
                reason: "no session bus".into()
            }
        );
        assert!(error.to_string().contains("no session bus"));
        assert!(!store.file.path().exists());
    }

    #[test]
    fn file_only_never_touches_the_keyring_on_save() {
        let (_home, keyring, store) = fixture();
        keyring.insert(SVC, "ref", "old");
        store.set_mode(File);
        keyring.fail(&[Op::Set, Op::Delete], &locked());
        store.set(SVC, "ref", "new").unwrap();
        assert_eq!(keyring.peek(SVC, "ref").as_deref(), Some("old"));
        assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), Some("new"));
    }

    /// A keyring save removes the ref from the file, in both keyring modes,
    /// so an older file copy never shadows it.
    #[test]
    fn a_keyring_save_takes_the_ref_out_of_the_file() {
        for mode in [Auto, Keyring] {
            let (_home, keyring, store) = fixture();
            store.set_mode(File);
            store.set(SVC, "ref", "old").unwrap();
            store.set(SVC, "other", "kept").unwrap();
            store.set_mode(mode);
            store.set(SVC, "ref", "new").unwrap();
            assert_eq!(keyring.peek(SVC, "ref").as_deref(), Some("new"));
            assert_eq!(store.file.entry(SVC, "ref").unwrap(), FileEntry::Absent);
            assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), Some("new"));
            assert_eq!(store.get(SVC, "other").unwrap().as_deref(), Some("kept"));
        }
    }

    #[test]
    fn a_failed_file_cleanup_preserves_the_previous_value_after_restart() {
        for mode in [Auto, Keyring] {
            for previous in [Some("original"), None] {
                for after_unlink in [false, true] {
                    let (home, keyring, mut store) = fixture();
                    store.set_mode(mode);
                    keyring.insert(SVC, "ref", "older");
                    store.file.put(SVC, "ref", previous).unwrap();
                    store.file.fail_remove_after_unlink = Some(after_unlink);
                    let error = store.set(SVC, "ref", "replacement").unwrap_err();
                    assert!(matches!(error, SecretError::File { .. }));
                    assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), previous);
                    assert_eq!(keyring.peek(SVC, "ref").as_deref(), previous);
                    drop(store);
                    let reopened =
                        Store::new(keyring, FileStore::new(home.path().join("credentials")));
                    assert_eq!(reopened.get(SVC, "ref").unwrap().as_deref(), previous);
                    reopened.set(SVC, "ref", "replacement").unwrap();
                    assert_eq!(
                        reopened.get(SVC, "ref").unwrap().as_deref(),
                        Some("replacement")
                    );
                }
            }
        }
    }

    #[test]
    fn reads_and_deletes_do_not_depend_on_the_mode() {
        for mode in [Auto, Keyring, File] {
            let (_home, keyring, store) = fixture();
            keyring.insert(SVC, "in-keyring", "k");
            keyring.insert(SVC, "shadowed", "stale");
            store.file.put(SVC, "in-file", Some("f")).unwrap();
            store.file.put(SVC, "shadowed", Some("current")).unwrap();
            store.set_mode(mode);
            assert_eq!(store.get(SVC, "in-keyring").unwrap().as_deref(), Some("k"));
            assert_eq!(store.get(SVC, "in-file").unwrap().as_deref(), Some("f"));
            assert_eq!(
                store.get(SVC, "shadowed").unwrap().as_deref(),
                Some("current")
            );
            assert_eq!(
                store.location(SVC, "in-keyring").unwrap(),
                Some(Location::Keyring)
            );
            assert_eq!(
                store.location(SVC, "shadowed").unwrap(),
                Some(Location::File)
            );
            assert_eq!(store.location(SVC, "missing").unwrap(), None);
            for secret_ref in ["in-keyring", "in-file", "shadowed"] {
                store.clear(SVC, secret_ref).unwrap();
                assert_eq!(store.get(SVC, secret_ref).unwrap(), None, "{mode:?}");
                assert_eq!(keyring.peek(SVC, secret_ref), None);
            }
            assert!(!store.file.path().exists());
        }
    }

    /// A delete while the keyring is away leaves a tombstone, so the
    /// keyring copy does not come back; a move then deletes that copy.
    #[test]
    fn a_delete_without_the_keyring_stays_deleted() {
        let (_home, keyring, store) = fixture();
        keyring.insert(SVC, "ref", "secret");
        keyring.fail(ALL, &unavailable());
        store.clear(SVC, "ref").unwrap();
        assert_eq!(store.file.entry(SVC, "ref").unwrap(), FileEntry::Tombstone);
        keyring.heal();
        assert_eq!(store.get(SVC, "ref").unwrap(), None);
        assert_eq!(store.location(SVC, "ref").unwrap(), None);
        assert_eq!(
            store.move_one(SVC, "ref", Location::Keyring),
            MoveOutcome::Cleared
        );
        assert_eq!(keyring.peek(SVC, "ref"), None);
        assert!(!store.file.path().exists());
    }

    /// A delete the keyring refuses still hides a file copy, and creates
    /// no file when there was none.
    #[test]
    fn a_refused_delete_tombstones_only_a_file_copy() {
        let (_home, keyring, store) = fixture();
        keyring.fail(&[Op::Delete], &locked());
        assert!(store.clear(SVC, "nowhere").is_err());
        assert!(!store.file.path().exists());
        store.file.put(SVC, "ref", Some("secret")).unwrap();
        assert!(store.clear(SVC, "ref").is_err());
        assert_eq!(store.file.entry(SVC, "ref").unwrap(), FileEntry::Tombstone);
        assert_eq!(store.get(SVC, "ref").unwrap(), None);
    }

    #[test]
    fn moves_follow_the_mode_and_verify() {
        let (_home, keyring, store) = fixture();
        store.set_mode(File);
        store.set(SVC, "a", "secret-a").unwrap();
        store.set(SVC, "b", "secret-b").unwrap();
        keyring.insert(SVC, "c", "secret-c");

        store.set_mode(Auto);
        let target = store.mode().target();
        assert_eq!(target, Location::Keyring);
        for (secret_ref, outcome) in [
            ("a", MoveOutcome::Moved),
            ("b", MoveOutcome::Moved),
            ("c", MoveOutcome::Unchanged),
            ("none", MoveOutcome::Unchanged),
        ] {
            assert_eq!(
                store.move_one(SVC, secret_ref, target),
                outcome,
                "{secret_ref}"
            );
        }
        assert!(!store.file.path().exists());
        assert_eq!(keyring.peek(SVC, "a").as_deref(), Some("secret-a"));

        store.set_mode(File);
        let target = store.mode().target();
        for secret_ref in ["a", "b", "c"] {
            assert_eq!(store.move_one(SVC, secret_ref, target), MoveOutcome::Moved);
            assert_eq!(keyring.peek(SVC, secret_ref), None);
            assert_eq!(
                store.location(SVC, secret_ref).unwrap(),
                Some(Location::File)
            );
        }
        assert_eq!(store.move_one(SVC, "a", target), MoveOutcome::Unchanged);
    }

    /// The keyring locks part-way: the credentials that fail stay readable
    /// where they were, the others move.
    #[test]
    fn a_partial_move_leaves_failures_readable() {
        let (_home, keyring, store) = fixture();
        store.set_mode(File);
        for secret_ref in ["a", "b", "c"] {
            store
                .set(SVC, secret_ref, &format!("secret-{secret_ref}"))
                .unwrap();
        }
        keyring.fail_for(Op::Set, "b", &locked());
        keyring.fail_for(Op::Get, "c", &unavailable());
        let outcomes: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|secret_ref| store.move_one(SVC, secret_ref, Location::Keyring))
            .collect();
        assert_eq!(outcomes[0], MoveOutcome::Moved);
        assert_eq!(
            outcomes[1],
            MoveOutcome::Failed {
                reason: "The system keyring is locked.".into()
            }
        );
        assert!(
            matches!(&outcomes[2], MoveOutcome::Failed { reason } if reason.contains("no session bus"))
        );
        keyring.heal();
        for secret_ref in ["a", "b", "c"] {
            assert_eq!(
                store.get(SVC, secret_ref).unwrap(),
                Some(format!("secret-{secret_ref}"))
            );
        }
        assert_eq!(store.location(SVC, "b").unwrap(), Some(Location::File));
    }

    #[test]
    fn a_copy_that_reads_back_wrong_is_not_moved() {
        let (_home, keyring, store) = fixture();
        store.file.put(SVC, "ref", Some("secret")).unwrap();
        keyring.store_instead(Some("mangled"));
        assert!(matches!(
            store.move_one(SVC, "ref", Location::Keyring),
            MoveOutcome::Failed { .. }
        ));
        assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), Some("secret"));
        assert_eq!(store.location(SVC, "ref").unwrap(), Some(Location::File));
    }

    #[test]
    fn a_source_that_cannot_be_deleted_is_reported() {
        let (_home, keyring, store) = fixture();
        keyring.insert(SVC, "ref", "secret");
        keyring.fail(&[Op::Delete], &locked());
        assert_eq!(
            store.move_one(SVC, "ref", Location::File),
            MoveOutcome::MovedOldCopyKept {
                reason: "The system keyring is locked.".into()
            }
        );
        assert_eq!(store.get(SVC, "ref").unwrap().as_deref(), Some("secret"));
    }

    #[test]
    fn the_keyring_state_is_reported_without_secrets() {
        let (_home, keyring, store) = fixture();
        assert_eq!(store.keyring_state(), KeyringState::Available);
        keyring.fail(&[Op::Availability], &unavailable());
        assert_eq!(
            store.keyring_state(),
            KeyringState::Unavailable {
                reason: "no session bus".into()
            }
        );
        keyring.heal();
        keyring.fail(&[Op::Availability], &locked());
        assert!(matches!(store.keyring_state(), KeyringState::Error { .. }));
    }

    /// A broken file fails every operation with its path, keyring saves
    /// included, and is left as it is.
    #[test]
    fn a_corrupt_file_blocks_and_is_kept() {
        let (_home, keyring, store) = fixture();
        std::fs::create_dir(store.file.path().parent().unwrap()).unwrap();
        std::fs::write(
            store.file.path(),
            "{\"version\":1,\"entries\":{\"x\":\"sk-1",
        )
        .unwrap();
        keyring.insert(SVC, "ref", "secret");
        let path = store.file.path().display().to_string();
        for result in [
            store.set(SVC, "ref", "new"),
            store.get(SVC, "ref").map(|_| ()),
            store.clear(SVC, "ref"),
            store.location(SVC, "ref").map(|_| ()),
        ] {
            let message = result.unwrap_err().to_string();
            assert!(message.contains(&path), "{message}");
            assert!(!message.contains("sk-1"), "{message}");
        }
        assert!(matches!(
            store.move_one(SVC, "ref", Location::File),
            MoveOutcome::Failed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(store.file.path()).unwrap(),
            "{\"version\":1,\"entries\":{\"x\":\"sk-1"
        );
    }
}
