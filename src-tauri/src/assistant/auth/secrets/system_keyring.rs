//! The OS keyring behind [`KeyringBackend`], and the rule that decides when
//! a keyring failure means "no keyring on this machine" (the file may take
//! the secret) rather than "the keyring said no" (nothing is written).

/// How a keyring operation failed. Neither variant carries a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyringFailure {
    /// This machine has no keyring to talk to; the reason says why.
    Unavailable(String),
    /// A keyring exists but refused or failed: locked, prompt dismissed,
    /// access denied, timeout, or anything not classified. The message
    /// tells the user what to do.
    Failed(String),
}

/// One keyring, addressed by service name and secret ref.
pub(crate) trait KeyringBackend: Send + Sync {
    fn set(&self, service: &str, secret_ref: &str, secret: &str) -> Result<(), KeyringFailure>;
    /// `Ok(None)` when the keyring holds no entry for the ref.
    fn get(&self, service: &str, secret_ref: &str) -> Result<Option<String>, KeyringFailure>;
    /// Deleting an entry that does not exist succeeds.
    fn delete(&self, service: &str, secret_ref: &str) -> Result<(), KeyringFailure>;
    /// Whether a keyring is reachable, without reading or writing an entry
    /// on Linux; elsewhere it looks up one entry that never exists.
    fn availability(&self) -> Result<(), KeyringFailure>;
}

const RETRY_OR_SWITCH: &str =
    "or switch credential storage to \"CLAI credentials file\" in Settings";

/// What the session bus says about a Secret Service provider.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BusProbe {
    /// The bus answered: nobody owns `org.freedesktop.secrets` and nothing
    /// can be activated under that name.
    NoProvider,
    /// A provider owns the name or can be activated.
    ProviderPresent,
    /// The bus could not answer the question.
    Unknown(String),
}

#[cfg(target_os = "linux")]
const SECRET_SERVICE_NAME: &str = "org.freedesktop.secrets";

/// Linux: `NoStorageAccess` (locked, prompt dismissed, no default
/// collection) is always an error. A `PlatformFailure` falls back to the
/// file only when the session bus confirms there is no Secret Service
/// provider at all; a provider that exists but fails is an error.
#[cfg(target_os = "linux")]
pub(crate) fn classify_linux(
    error: keyring::Error,
    probe: impl FnOnce() -> BusProbe,
) -> KeyringFailure {
    use dbus_secret_service::Error as SsError;
    match error {
        keyring::Error::NoStorageAccess(inner) => KeyringFailure::Failed(no_access_message(
            inner.downcast_ref::<SsError>(),
            inner.as_ref(),
        )),
        keyring::Error::PlatformFailure(inner) => {
            if let Some(ss @ (SsError::Locked | SsError::Prompt | SsError::NoResult)) =
                inner.downcast_ref::<SsError>()
            {
                return KeyringFailure::Failed(no_access_message(Some(ss), inner.as_ref()));
            }
            match probe() {
                BusProbe::NoProvider => KeyringFailure::Unavailable(format!(
                    "no Secret Service provider ({SECRET_SERVICE_NAME}) is running or installed"
                )),
                BusProbe::ProviderPresent => KeyringFailure::Failed(format!(
                    "The system keyring ({SECRET_SERVICE_NAME}) is installed but failed: {inner}. \
                     Start or unlock it and retry, {RETRY_OR_SWITCH}."
                )),
                BusProbe::Unknown(reason) => KeyringFailure::Failed(format!(
                    "The system keyring failed ({inner}) and the session bus could not say \
                     whether one is installed ({reason}). Retry, {RETRY_OR_SWITCH}."
                )),
            }
        }
        other => KeyringFailure::Failed(other_message(&other)),
    }
}

#[cfg(target_os = "linux")]
fn no_access_message(
    ss: Option<&dbus_secret_service::Error>,
    inner: &(dyn std::error::Error + Send + Sync),
) -> String {
    use dbus_secret_service::Error as SsError;
    match ss {
        Some(SsError::Locked) => {
            format!("The system keyring is locked. Unlock it and retry, {RETRY_OR_SWITCH}.")
        }
        Some(SsError::Prompt) => format!(
            "The system keyring's unlock prompt was dismissed. Retry and unlock it, \
             {RETRY_OR_SWITCH}."
        ),
        Some(SsError::NoResult) => format!(
            "The system keyring has no default collection. Create one with your keyring \
             manager (for example Seahorse) and retry, {RETRY_OR_SWITCH}."
        ),
        // Our own messages (see `create_default_collection`) and anything
        // else the keyring crate reports as no access.
        _ => format!("The system keyring refused access: {inner}"),
    }
}

/// macOS and Windows: `NoStorageAccess` means no usable keychain (macOS:
/// none, missing, invalid or read-only) or no logon session (Windows).
/// Everything else, including denied access and cancelled prompts, is an
/// error. Compiled on Linux under test so it is tested on every platform.
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn classify_other(error: keyring::Error) -> KeyringFailure {
    match error {
        keyring::Error::NoStorageAccess(inner) => KeyringFailure::Unavailable(inner.to_string()),
        keyring::Error::PlatformFailure(inner) => KeyringFailure::Failed(format!(
            "The system keyring refused the operation: {inner}. Unlock it or allow CLAI \
             access and retry, {RETRY_OR_SWITCH}."
        )),
        other => KeyringFailure::Failed(other_message(&other)),
    }
}

/// The remaining keyring errors, worded without the stored bytes that
/// `BadEncoding` carries.
fn other_message(error: &keyring::Error) -> String {
    match error {
        keyring::Error::BadEncoding(_) => {
            "The system keyring holds a value for this credential that is not text. \
             Save the credential again."
                .to_string()
        }
        keyring::Error::Ambiguous(_) => {
            "The system keyring holds more than one entry for this credential. Remove the \
             duplicates with your keyring manager and retry."
                .to_string()
        }
        other => format!("The system keyring failed: {other}"),
    }
}

/// The keyring of a process that must not use one: always unavailable.
pub(crate) struct NoKeyring;

impl KeyringBackend for NoKeyring {
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), KeyringFailure> {
        self.availability()
    }
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, KeyringFailure> {
        self.availability().map(|()| None)
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), KeyringFailure> {
        self.availability()
    }
    fn availability(&self) -> Result<(), KeyringFailure> {
        Err(KeyringFailure::Unavailable(
            "not used by this process".into(),
        ))
    }
}

/// The OS keyring through the `keyring` crate. Never used by tests.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct SystemKeyring;

#[cfg_attr(test, allow(dead_code))]
impl SystemKeyring {
    fn entry(service: &str, secret_ref: &str) -> Result<keyring::Entry, KeyringFailure> {
        keyring::Entry::new(service, secret_ref).map_err(classify)
    }
}

#[cfg_attr(test, allow(dead_code))]
fn classify(error: keyring::Error) -> KeyringFailure {
    #[cfg(target_os = "linux")]
    {
        classify_linux(error, probe_session_bus)
    }
    #[cfg(not(target_os = "linux"))]
    {
        classify_other(error)
    }
}

impl KeyringBackend for SystemKeyring {
    fn set(&self, service: &str, secret_ref: &str, secret: &str) -> Result<(), KeyringFailure> {
        let entry = Self::entry(service, secret_ref)?;
        set_password_creating_default_collection(&entry, secret).map_err(classify)
    }

    fn get(&self, service: &str, secret_ref: &str) -> Result<Option<String>, KeyringFailure> {
        match Self::entry(service, secret_ref)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(classify(error)),
        }
    }

    fn delete(&self, service: &str, secret_ref: &str) -> Result<(), KeyringFailure> {
        match Self::entry(service, secret_ref)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(classify(error)),
        }
    }

    fn availability(&self) -> Result<(), KeyringFailure> {
        // Asking the bus cannot raise an unlock prompt; reading an entry
        // from a locked collection could.
        #[cfg(target_os = "linux")]
        {
            match probe_session_bus() {
                BusProbe::ProviderPresent => Ok(()),
                BusProbe::NoProvider => Err(KeyringFailure::Unavailable(format!(
                    "no Secret Service provider ({SECRET_SERVICE_NAME}) is running or installed"
                ))),
                BusProbe::Unknown(reason) => Err(KeyringFailure::Failed(format!(
                    "The session bus could not say whether a system keyring is installed: \
                     {reason}"
                ))),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.get(super::SERVICE_NAME, "clai-keyring-availability-check")
                .map(|_| ())
        }
    }
}

/// Asks the session bus whether a Secret Service provider exists, by its
/// well-known name, so every provider (gnome-keyring, KWallet, KeePassXC,
/// oo7) is treated alike and no package is assumed.
#[cfg(target_os = "linux")]
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn probe_session_bus() -> BusProbe {
    use dbus::blocking::Connection;

    probe_connection(Connection::new_session())
}

#[cfg(target_os = "linux")]
pub(super) fn probe_connection(
    connection: Result<dbus::blocking::Connection, dbus::Error>,
) -> BusProbe {
    use std::time::Duration;

    let connection = match connection {
        Ok(connection) => connection,
        Err(error) => {
            return BusProbe::Unknown(error.message().unwrap_or("cannot connect").to_string())
        }
    };
    let bus = connection.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        Duration::from_secs(5),
    );
    let owned: Result<(bool,), dbus::Error> = bus.method_call(
        "org.freedesktop.DBus",
        "NameHasOwner",
        (SECRET_SERVICE_NAME,),
    );
    let activatable: Result<(Vec<String>,), dbus::Error> =
        bus.method_call("org.freedesktop.DBus", "ListActivatableNames", ());
    probe_answer(
        owned.map(|(owned,)| owned),
        activatable.map(|(names,)| names),
    )
}

/// The probe's verdict from the two bus answers. Either answer showing a
/// provider is enough; "no provider" needs both answers.
#[cfg(target_os = "linux")]
fn probe_answer(
    owned: Result<bool, dbus::Error>,
    activatable: Result<Vec<String>, dbus::Error>,
) -> BusProbe {
    let listed = |names: &Vec<String>| names.iter().any(|name| name == SECRET_SERVICE_NAME);
    match (owned, activatable) {
        (Ok(true), _) => BusProbe::ProviderPresent,
        (_, Ok(names)) if listed(&names) => BusProbe::ProviderPresent,
        (Ok(false), Ok(_)) => BusProbe::NoProvider,
        (Err(error), _) | (_, Err(error)) => {
            BusProbe::Unknown(error.message().unwrap_or("no answer").to_string())
        }
    }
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
#[cfg_attr(test, allow(dead_code))]
fn set_password_creating_default_collection(
    entry: &keyring::Entry,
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
#[cfg_attr(test, allow(dead_code))]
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
#[cfg_attr(test, allow(dead_code))]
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

/// An in-memory keyring whose failures can be scripted per operation.
#[cfg(test)]
pub(crate) mod fake {
    use super::{KeyringBackend, KeyringFailure};
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Op {
        Set,
        Get,
        Delete,
        Availability,
    }

    #[derive(Default)]
    pub(crate) struct FakeKeyring {
        entries: Mutex<HashMap<(String, String), String>>,
        /// `(operation, ref or every ref, failure)`.
        failures: Mutex<Vec<(Op, Option<String>, KeyringFailure)>>,
        /// When set, `set` stores this instead of the secret.
        stores_instead: Mutex<Option<String>>,
    }

    impl FakeKeyring {
        /// Makes every listed operation fail, for every ref.
        pub(crate) fn fail(&self, ops: &[Op], failure: &KeyringFailure) {
            for op in ops {
                self.failures
                    .lock()
                    .unwrap()
                    .push((*op, None, failure.clone()));
            }
        }

        /// Makes one operation fail for one ref.
        pub(crate) fn fail_for(&self, op: Op, secret_ref: &str, failure: &KeyringFailure) {
            self.failures
                .lock()
                .unwrap()
                .push((op, Some(secret_ref.to_string()), failure.clone()));
        }

        pub(crate) fn heal(&self) {
            self.failures.lock().unwrap().clear();
        }

        pub(crate) fn store_instead(&self, value: Option<&str>) {
            *self.stores_instead.lock().unwrap() = value.map(str::to_string);
        }

        pub(crate) fn insert(&self, service: &str, secret_ref: &str, secret: &str) {
            self.entries.lock().unwrap().insert(
                (service.to_string(), secret_ref.to_string()),
                secret.to_string(),
            );
        }

        /// The entry as stored, bypassing any scripted failure.
        pub(crate) fn peek(&self, service: &str, secret_ref: &str) -> Option<String> {
            self.entries
                .lock()
                .unwrap()
                .get(&(service.to_string(), secret_ref.to_string()))
                .cloned()
        }

        fn check(&self, op: Op, secret_ref: Option<&str>) -> Result<(), KeyringFailure> {
            let failures = self.failures.lock().unwrap();
            let failure = failures.iter().find(|(failing, only, _)| {
                *failing == op && only.as_deref().is_none_or(|only| Some(only) == secret_ref)
            });
            match failure {
                Some((_, _, failure)) => Err(failure.clone()),
                None => Ok(()),
            }
        }
    }

    impl KeyringBackend for FakeKeyring {
        fn set(&self, service: &str, secret_ref: &str, secret: &str) -> Result<(), KeyringFailure> {
            self.check(Op::Set, Some(secret_ref))?;
            let stored = self.stores_instead.lock().unwrap().clone();
            self.insert(service, secret_ref, stored.as_deref().unwrap_or(secret));
            Ok(())
        }

        fn get(&self, service: &str, secret_ref: &str) -> Result<Option<String>, KeyringFailure> {
            self.check(Op::Get, Some(secret_ref))?;
            Ok(self.peek(service, secret_ref))
        }

        fn delete(&self, service: &str, secret_ref: &str) -> Result<(), KeyringFailure> {
            self.check(Op::Delete, Some(secret_ref))?;
            self.entries
                .lock()
                .unwrap()
                .remove(&(service.to_string(), secret_ref.to_string()));
            Ok(())
        }

        fn availability(&self) -> Result<(), KeyringFailure> {
            self.check(Op::Availability, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn dbus_error(name: &str) -> dbus::Error {
        dbus::Error::new_custom(name, "synthetic")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_needs_both_answers_to_rule_a_provider_out() {
        let names = |list: &[&str]| Ok(list.iter().map(|name| name.to_string()).collect());
        fn failed<T>() -> Result<T, dbus::Error> {
            Err(dbus_error("org.freedesktop.DBus.Error.AccessDenied"))
        }
        assert_eq!(
            probe_answer(Ok(true), names(&[])),
            BusProbe::ProviderPresent
        );
        assert_eq!(probe_answer(Ok(true), failed()), BusProbe::ProviderPresent);
        assert_eq!(
            probe_answer(Ok(false), names(&["org.freedesktop.secrets"])),
            BusProbe::ProviderPresent
        );
        assert_eq!(
            probe_answer(failed(), names(&["org.freedesktop.secrets"])),
            BusProbe::ProviderPresent
        );
        assert_eq!(
            probe_answer(Ok(false), names(&["org.freedesktop.Notifications"])),
            BusProbe::NoProvider
        );
        assert!(matches!(
            probe_answer(Ok(false), failed()),
            BusProbe::Unknown(_)
        ));
        assert!(matches!(
            probe_answer(failed(), names(&[])),
            BusProbe::Unknown(_)
        ));
    }

    #[test]
    fn only_no_storage_access_falls_back_outside_linux() {
        let boxed = |text: &str| -> Box<dyn std::error::Error + Send + Sync> { text.into() };
        assert!(matches!(
            classify_other(keyring::Error::NoStorageAccess(boxed("no keychain"))),
            KeyringFailure::Unavailable(reason) if reason == "no keychain"
        ));
        for error in [
            keyring::Error::PlatformFailure(boxed("user canceled")),
            keyring::Error::BadEncoding(b"sk-secret-bytes".to_vec()),
            keyring::Error::Invalid("service".into(), "empty".into()),
            keyring::Error::TooLong("user".into(), 8),
        ] {
            let KeyringFailure::Failed(message) = classify_other(error) else {
                panic!("must not fall back");
            };
            assert!(!message.contains("sk-secret-bytes"), "{message}");
        }
    }

    /// Pins the downcast to the `dbus-secret-service` version `keyring`
    /// uses: built through `keyring`'s own decoder, a version split stops
    /// compiling instead of silently classifying every error as a fallback.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_no_access_is_never_a_fallback() {
        use dbus_secret_service::Error as SsError;
        use keyring::secret_service::decode_error;
        let no_probe = || -> BusProbe { panic!("a refusal needs no probe") };
        for (error, hint) in [
            (SsError::Locked, "locked"),
            (SsError::Prompt, "dismissed"),
            (SsError::NoResult, "default collection"),
        ] {
            let decoded = decode_error(error);
            assert!(matches!(decoded, keyring::Error::NoStorageAccess(_)));
            let KeyringFailure::Failed(message) = classify_linux(decoded, no_probe) else {
                panic!("a refusal must not fall back");
            };
            assert!(message.contains(hint), "{message}");
        }
        // The same errors wrapped as a platform failure are refusals too.
        let wrapped = keyring::Error::PlatformFailure(Box::new(SsError::Locked));
        assert!(matches!(
            classify_linux(wrapped, no_probe),
            KeyringFailure::Failed(_)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_platform_failure_falls_back_only_without_a_provider() {
        use dbus_secret_service::Error as SsError;
        use keyring::secret_service::decode_error;
        let failure = || decode_error(SsError::Unavailable);
        assert!(matches!(failure(), keyring::Error::PlatformFailure(_)));
        assert!(matches!(
            classify_linux(failure(), || BusProbe::NoProvider),
            KeyringFailure::Unavailable(_)
        ));
        assert!(matches!(
            classify_linux(failure(), || BusProbe::ProviderPresent),
            KeyringFailure::Failed(_)
        ));
        assert!(matches!(
            classify_linux(failure(), || BusProbe::Unknown("denied".into())),
            KeyringFailure::Failed(_)
        ));
        // A D-Bus timeout from an installed provider is an error.
        let timeout = decode_error(SsError::Dbus(dbus_error(
            "org.freedesktop.DBus.Error.NoReply",
        )));
        assert!(matches!(
            classify_linux(timeout, || BusProbe::ProviderPresent),
            KeyringFailure::Failed(_)
        ));
        // Errors that are not about reaching the keyring never probe.
        assert!(matches!(
            classify_linux(keyring::Error::BadEncoding(vec![0xff]), || panic!(
                "no probe"
            )),
            KeyringFailure::Failed(_)
        ));
    }
}
