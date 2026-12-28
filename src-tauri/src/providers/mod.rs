//! AI Provider detection and validation.
//!
//! This module handles detecting which AI CLI tools are available on the system
//! and validating that they can be executed.
//!
//! # Platform Support
//!
//! - **Linux/macOS**: Uses `which` to check command availability
//! - **Windows**: Uses `where` to check command availability

use serde::{Deserialize, Serialize};
use std::process::Command;

use crate::config::AiProvider;
use crate::windows_console::HideConsoleWindow;

// =============================================================================
// Available Provider Info
// =============================================================================

/// Information about an available AI provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableProvider {
    /// The provider type
    pub provider: AiProvider,

    /// Human-readable name
    pub name: String,

    /// CLI command
    pub command: String,

    /// Version string (if detected)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    /// Whether the provider is available and working
    pub available: bool,

    /// Error message if not available
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AvailableProvider {
    /// Creates info for an available provider.
    fn available(provider: AiProvider, version: Option<String>) -> Self {
        Self {
            name: provider.display_name().to_string(),
            command: provider.command().to_string(),
            provider,
            version,
            available: true,
            error: None,
        }
    }

    /// Creates info for an unavailable provider.
    fn unavailable(provider: AiProvider, error: String) -> Self {
        Self {
            name: provider.display_name().to_string(),
            command: provider.command().to_string(),
            provider,
            version: None,
            available: false,
            error: Some(error),
        }
    }
}

// =============================================================================
// Detection
// =============================================================================

/// Checks if we're running inside a Snap sandbox.
#[allow(dead_code)]
pub fn is_snap() -> bool {
    std::env::var("SNAP").is_ok()
}

/// A [`Command`] for a probe of the user's system.
pub(crate) fn get_host_command(cmd: &str) -> Command {
    let mut command = Command::new(cmd);
    // Probes (`which`/`where`, `--version`, `xdg-mime`) must never flash a
    // console window on Windows; see windows_console.rs.
    command.hide_console_window();
    command
}

/// Common user-local binary paths to search when command isn't in PATH.
/// These are relative to the user's home directory. Only used by the
/// non-Windows `command_exists` fallback (Windows relies on `where`).
#[cfg(not(target_os = "windows"))]
const USER_BIN_PATHS: &[&str] = &[
    ".local/bin",      // Standard XDG user binaries
    ".bun/bin",        // Bun global installs
    ".npm-global/bin", // npm global installs (custom prefix)
    ".npm/bin",        // npm global installs (alternative)
    ".cargo/bin",      // Rust/Cargo tools
    "go/bin",          // Go binaries
    ".deno/bin",       // Deno
];

/// The user's home directory, from `$HOME`. Only used by the non-Windows
/// `command_exists` fallback.
#[cfg(not(target_os = "windows"))]
pub fn get_home_dir() -> Option<String> {
    std::env::var("HOME").ok()
}

/// Checks if a command exists on the system.
/// First checks PATH, then falls back to common user binary locations.
pub(crate) fn command_exists(cmd: &str) -> bool {
    #[cfg(target_os = "windows")]
    let check_cmd = "where";

    #[cfg(not(target_os = "windows"))]
    let check_cmd = "which";

    // First try the standard PATH lookup
    let mut command = get_host_command(check_cmd);
    command.arg(cmd);

    if let Ok(output) = command.output() {
        if output.status.success() {
            return true;
        }
    }

    // Fall back to checking common user binary paths
    #[cfg(not(target_os = "windows"))]
    if let Some(home) = get_home_dir() {
        for dir in USER_BIN_PATHS {
            let path = format!("{}/{}/{}", home, dir, cmd);
            if std::path::Path::new(&path).is_file() {
                return true;
            }
        }
    }

    false
}

/// Resolves a CLI command to an absolute path, searching PATH and then
/// the common user bin dirs under the home directory. Mirrors
/// [`command_exists`] but returns the resolved path.
///
/// Why this matters on the execution path: a GUI-launched app inherits the
/// desktop session's minimal PATH (not your login shell's) — so a bare `codex`
/// often won't resolve at spawn time even though it's installed. Resolving to
/// an absolute path up front sidesteps that.
///
/// A value that already contains a path separator is returned unchanged (the
/// user gave an explicit path). Returns `None` if the command can't be found
/// anywhere, so callers fall back to the bare name and the usual "not found"
/// spawn error.
pub(crate) fn resolve_command_path(cmd: &str) -> Option<String> {
    if cmd.contains('/') {
        return Some(cmd.to_string());
    }

    #[cfg(target_os = "windows")]
    let which = "where";
    #[cfg(not(target_os = "windows"))]
    let which = "which";

    let mut command = get_host_command(which);
    command.arg(cmd);
    if let Ok(output) = command.output() {
        if output.status.success() {
            if let Some(path) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
            {
                return Some(path.to_string());
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    if let Some(home) = get_home_dir() {
        for dir in USER_BIN_PATHS {
            let path = format!("{}/{}/{}", home, dir, cmd);
            if std::path::Path::new(&path).is_file() {
                return Some(path);
            }
        }
    }

    None
}

/// Builds a [`tokio::process::Command`] for running a host CLI binary.
///
/// Callers append the CLI's own arguments with `.arg(...)` afterwards.
pub(crate) fn build_host_cli_command(
    binary: &str,
    envs: &[(&str, &str)],
    working_dir: Option<&std::path::Path>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    for (key, value) in envs {
        command.env(key, value);
    }
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    // Provider CLIs are background children of a GUI app; without this every
    // session spawn would flash a console window on Windows
    // (windows_console.rs).
    command.hide_console_window();
    command
}

/// Gets the version of a command by running `<cmd> --version`.
/// Currently unused for performance reasons, but kept for future use.
#[allow(dead_code)]
fn get_command_version(cmd: &str) -> Option<String> {
    let mut command = get_host_command(cmd);
    command.arg("--version");

    match command.output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            // Take first line, trim whitespace
            version.lines().next().map(|s| s.trim().to_string())
        }
        _ => None,
    }
}

/// Checks if a provider is available and can be executed.
///
/// Note: Version detection is skipped for performance reasons.
/// Running `<cmd> --version` can take 1-2 seconds per provider,
/// causing noticeable UI delays when opening settings.
pub fn check_provider(provider: &AiProvider) -> AvailableProvider {
    let cmd = provider.command();

    // Check if command exists (fast - just runs `which`)
    if !command_exists(cmd) {
        return AvailableProvider::unavailable(
            provider.clone(),
            format!(
                "Command '{}' not found. Please install {}.",
                cmd,
                provider.display_name()
            ),
        );
    }

    // Skip version detection for performance - spawning CLIs is slow
    AvailableProvider::available(provider.clone(), None)
}

/// First-run detection of the CLI providers clai supports. Returns the
/// `provider_id`s (matching `ProviderConnection.provider_id`) whose CLI is
/// present on the host so the caller can auto-register connections, removing
/// the need for the user to configure a provider manually before first use.
pub fn detect_supported_cli_providers() -> Vec<&'static str> {
    let mut found = Vec::new();
    if check_provider(&AiProvider::Claude { model: None }).available {
        found.push(crate::assistant::providers::cli::CLAUDE_CODE_PROVIDER_ID);
    }
    if check_provider(&AiProvider::Codex { model: None }).available {
        found.push(crate::assistant::providers::cli::CODEX_PROVIDER_ID);
    }
    if check_provider(&AiProvider::OpenCode { model: None }).available {
        found.push(crate::assistant::providers::cli::OPENCODE_PROVIDER_ID);
    }
    found
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &tokio::process::Command) -> Vec<String> {
        let std = command.as_std();
        let mut out = vec![std.get_program().to_string_lossy().into_owned()];
        out.extend(std.get_args().map(|a| a.to_string_lossy().into_owned()));
        out
    }

    #[test]
    fn host_cli_command_runs_binary_directly() {
        let command = build_host_cli_command(
            "/usr/bin/codex",
            &[("MCP_TIMEOUT", "3600000")],
            Some(std::path::Path::new("/home/u/ws")),
        );
        // Program is the binary itself; env is set on the process (not argv).
        assert_eq!(argv(&command), vec!["/usr/bin/codex".to_string()]);
        let std = command.as_std();
        let env: Vec<_> = std
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(env.contains(&("MCP_TIMEOUT".to_string(), Some("3600000".to_string()))));
        assert_eq!(
            std.get_current_dir(),
            Some(std::path::Path::new("/home/u/ws"))
        );
    }

    #[test]
    fn host_cli_command_appends_caller_args_after_binary() {
        let mut command = build_host_cli_command("codex", &[], None);
        command.arg("exec").arg("-");
        assert_eq!(
            argv(&command),
            vec!["codex".to_string(), "exec".to_string(), "-".to_string(),]
        );
    }

    #[test]
    fn resolve_command_path_passes_through_explicit_paths() {
        // A value with a separator is the user's explicit path — returned
        // unchanged, no PATH lookup.
        assert_eq!(
            resolve_command_path("/usr/bin/codex"),
            Some("/usr/bin/codex".to_string())
        );
        assert_eq!(
            resolve_command_path("./local/codex"),
            Some("./local/codex".to_string())
        );
    }

    #[test]
    fn test_available_provider_creation() {
        let provider = AiProvider::Claude { model: None };

        // Version is now optional (skipped for performance)
        let available = AvailableProvider::available(provider.clone(), None);
        assert!(available.available);
        assert_eq!(available.name, "Claude Code");
        assert_eq!(available.version, None);

        let unavailable = AvailableProvider::unavailable(provider, "Not found".to_string());
        assert!(!unavailable.available);
        assert_eq!(unavailable.error, Some("Not found".to_string()));
    }

    #[test]
    fn test_ai_provider_methods() {
        assert_eq!(AiProvider::OpenCode { model: None }.command(), "opencode");
        assert_eq!(AiProvider::Claude { model: None }.command(), "claude");
        assert_eq!(AiProvider::Gemini { model: None }.command(), "gemini");
        assert_eq!(AiProvider::Codex { model: None }.command(), "codex");

        let custom = AiProvider::Custom {
            command: "my-ai".to_string(),
            args: vec![],
            model: None,
        };
        assert_eq!(custom.command(), "my-ai");
    }
}
