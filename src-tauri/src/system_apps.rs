//! System application integration — open workspace files/folders in the
//! user's editor, terminal, or system-default app.
//!
//! GNOME-style "default applications", scoped to what a dev tool needs:
//! a curated probe table of editors/terminals (each entry carries its own
//! open-file / open-dir incantation, so users never write command
//! templates), the OS's own defaults via `xdg-open` / `xdg-mime` (the OS
//! owns the MIME → app table; we never rebuild it), and a `Custom…`
//! template as the escape hatch for anything not in the table. With no
//! editor chosen, a file opens in the system's text editor rather than by
//! its own type, so it is shown and never run.
//!
//! Terminal editors (nvim, vim, helix) can't be spawned detached — with
//! no TTY they die silently — so their table entries are flagged
//! `in_terminal` and route through the terminal resolution, each
//! terminal entry carrying the syntax that introduces a command to run
//! inside it (`gnome-terminal -- cmd`, `konsole -e cmd`, `kitty cmd`…).
//!
//! Terminal resolution has no xdg-mime equivalent (a known freedesktop
//! gap), so it's a chain: explicit user choice → `xdg-terminal-exec`
//! (the emerging standard; runs a command in the preferred terminal and
//! inherits cwd) → `$TERMINAL` → first available entry in the probe
//! table.
//!
//! Flatpak: every spawn goes through `flatpak-spawn --host` (the editor
//! and terminal live on the HOST), reusing the same plumbing as provider
//! CLI detection. `--directory` carries the working directory across.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::assistant::network::spawn_roots::{self, StartedBy};
use crate::providers::{command_exists, get_host_command, is_flatpak};
use crate::windows_console::HideConsoleWindow;

/// A probe-table entry the UI can offer in a dropdown.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SystemAppEntry {
    pub id: String,
    pub name: String,
}

/// Detection result for the Settings "Applications" section.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SystemAppsStatus {
    /// Editors from the probe table found on the host.
    pub editors: Vec<SystemAppEntry>,
    /// Terminals from the probe table found on the host.
    pub terminals: Vec<SystemAppEntry>,
    /// Pretty name of the xdg default handler for text/plain, when
    /// resolvable — shown as "System default (gedit)" in the dropdown.
    pub system_editor_name: Option<String>,
}

/// User selection persisted in `~/.clai/config.json`. `editor`/`terminal`
/// hold a probe-table id, the sentinel `"custom"`, or None for the
/// default behavior (the system's text editor for a file, xdg-open for a
/// folder / the terminal resolution chain).
#[derive(Debug, Clone, Default, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export, export_to = "bindings.ts")]
pub struct SystemAppsConfig {
    pub editor: Option<String>,
    /// Custom editor template; `{path}` is replaced with the file or
    /// directory being opened.
    pub editor_custom_command: Option<String>,
    pub terminal: Option<String>,
    /// Custom terminal template; `{dir}` is replaced with the working
    /// directory.
    pub terminal_custom_command: Option<String>,
}

/// Probe-table editor. `{path}` in the arg lists is replaced with the
/// file/directory being opened. `in_terminal` editors run inside the
/// resolved terminal instead of being spawned detached.
struct EditorSpec {
    id: &'static str,
    name: &'static str,
    bin: &'static str,
    file_args: &'static [&'static str],
    dir_args: &'static [&'static str],
    in_terminal: bool,
}

/// Editors offered on Unix (Linux + macOS). The CLI launchers are the
/// same on both.
const EDITORS_UNIX: &[EditorSpec] = &[
    EditorSpec {
        id: "vscode",
        name: "Visual Studio Code",
        bin: "code",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "cursor",
        name: "Cursor",
        bin: "cursor",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "zed",
        name: "Zed",
        bin: "zed",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "sublime",
        name: "Sublime Text",
        bin: "subl",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "vscodium",
        name: "VSCodium",
        bin: "codium",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "nvim",
        name: "Neovim",
        bin: "nvim",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
    EditorSpec {
        id: "vim",
        name: "Vim",
        bin: "vim",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
    EditorSpec {
        id: "helix",
        name: "Helix",
        bin: "hx",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
];

/// Editors offered on Windows. `code`/`cursor`/`codium`/`subl` install a
/// `*.cmd`/`*.exe` shim on `PATH`; `spawn_host_detached` resolves PATHEXT via
/// `where` and launches them directly (no `cmd` wrapper). `notepad` is always
/// present, guaranteeing the dropdown is never empty.
const EDITORS_WINDOWS: &[EditorSpec] = &[
    EditorSpec {
        id: "vscode",
        name: "Visual Studio Code",
        bin: "code",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "cursor",
        name: "Cursor",
        bin: "cursor",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "vscodium",
        name: "VSCodium",
        bin: "codium",
        file_args: &["--goto", "{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "sublime",
        name: "Sublime Text",
        bin: "subl",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "notepad",
        name: "Notepad",
        bin: "notepad",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: false,
    },
    EditorSpec {
        id: "nvim",
        name: "Neovim",
        bin: "nvim",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
    EditorSpec {
        id: "vim",
        name: "Vim",
        bin: "vim",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
    EditorSpec {
        id: "helix",
        name: "Helix",
        bin: "hx",
        file_args: &["{path}"],
        dir_args: &["{path}"],
        in_terminal: true,
    },
];

/// The editor probe table for the current OS. A runtime `cfg!` (not an
/// `#[cfg]` attribute) so every table compiles and type-checks on all
/// platforms — PR CI only builds Linux, so a Windows-only attribute branch
/// would ship unchecked.
fn editors() -> &'static [EditorSpec] {
    if cfg!(target_os = "windows") {
        EDITORS_WINDOWS
    } else {
        EDITORS_UNIX
    }
}

/// Probe-table terminal. `dir_args` open at a working directory
/// (`{dir}` substituted); `exec_args` introduce a command to run inside
/// the terminal (appended before the command itself).
struct TerminalSpec {
    id: &'static str,
    name: &'static str,
    bin: &'static str,
    /// Args that open the terminal at a working directory (`{dir}`
    /// substituted). When empty, the directory is instead applied as the
    /// spawned process's own working directory (see `spawn_terminal_spec`) —
    /// used by `cmd`/PowerShell, which inherit cwd rather than taking a flag.
    dir_args: &'static [&'static str],
    /// Introducer placed before an in-terminal command (e.g. `--`, `-e`).
    exec_args: &'static [&'static str],
    /// Whether this terminal can host an in-terminal editor command. The
    /// always-present fallbacks (`cmd`/PowerShell/Terminal.app) only open at
    /// a directory; routing an untrusted editor command through them would
    /// need shell-specific quoting we don't do, so they decline with a clear
    /// error and the user is pointed at a real terminal.
    runs_command: bool,
}

/// Terminals offered on Linux.
const TERMINALS_UNIX: &[TerminalSpec] = &[
    TerminalSpec {
        id: "ptyxis",
        name: "Ptyxis",
        bin: "ptyxis",
        dir_args: &["--working-directory", "{dir}"],
        exec_args: &["--"],
        runs_command: true,
    },
    TerminalSpec {
        id: "gnome-terminal",
        name: "GNOME Terminal",
        bin: "gnome-terminal",
        dir_args: &["--working-directory={dir}"],
        exec_args: &["--"],
        runs_command: true,
    },
    TerminalSpec {
        id: "konsole",
        name: "Konsole",
        bin: "konsole",
        dir_args: &["--workdir", "{dir}"],
        exec_args: &["-e"],
        runs_command: true,
    },
    TerminalSpec {
        id: "ghostty",
        name: "Ghostty",
        bin: "ghostty",
        dir_args: &["--working-directory={dir}"],
        exec_args: &["-e"],
        runs_command: true,
    },
    TerminalSpec {
        id: "kitty",
        name: "kitty",
        bin: "kitty",
        dir_args: &["--directory", "{dir}"],
        exec_args: &[],
        runs_command: true,
    },
    TerminalSpec {
        id: "alacritty",
        name: "Alacritty",
        bin: "alacritty",
        dir_args: &["--working-directory", "{dir}"],
        exec_args: &["-e"],
        runs_command: true,
    },
    TerminalSpec {
        id: "foot",
        name: "foot",
        bin: "foot",
        dir_args: &["-D", "{dir}"],
        exec_args: &[],
        runs_command: true,
    },
    TerminalSpec {
        id: "wezterm",
        name: "WezTerm",
        bin: "wezterm",
        dir_args: &["start", "--cwd", "{dir}"],
        exec_args: &["--"],
        runs_command: true,
    },
];

/// Terminals offered on Windows. Windows Terminal (`wt.exe`) hosts commands
/// cleanly (spawned directly, no `cmd` layer) so it is preferred when present;
/// `cmd`/PowerShell are always-present fallbacks so "open terminal" never
/// dead-ends on stock Windows 10 (where `wt` is often absent). The fallbacks
/// take no directory flag — empty `dir_args` means the directory is applied as
/// the spawned process's cwd — and open at a folder only.
const TERMINALS_WINDOWS: &[TerminalSpec] = &[
    TerminalSpec {
        id: "wt",
        name: "Windows Terminal",
        bin: "wt",
        dir_args: &["-d", "{dir}"],
        exec_args: &[],
        runs_command: true,
    },
    TerminalSpec {
        id: "powershell",
        name: "PowerShell",
        bin: "powershell",
        dir_args: &[],
        exec_args: &[],
        runs_command: false,
    },
    TerminalSpec {
        id: "cmd",
        name: "Command Prompt",
        bin: "cmd",
        dir_args: &[],
        exec_args: &[],
        runs_command: false,
    },
];

/// Terminals offered on macOS: probeable CLI terminals (if installed) plus
/// Terminal.app, which is always present but invisible to `which`, so it is
/// launched via `open -a` and offered unconditionally (open-at-folder only).
const TERMINALS_MACOS: &[TerminalSpec] = &[
    TerminalSpec {
        id: "kitty",
        name: "kitty",
        bin: "kitty",
        dir_args: &["--directory", "{dir}"],
        exec_args: &[],
        runs_command: true,
    },
    TerminalSpec {
        id: "alacritty",
        name: "Alacritty",
        bin: "alacritty",
        dir_args: &["--working-directory", "{dir}"],
        exec_args: &["-e"],
        runs_command: true,
    },
    TerminalSpec {
        id: "wezterm",
        name: "WezTerm",
        bin: "wezterm",
        dir_args: &["start", "--cwd", "{dir}"],
        exec_args: &["--"],
        runs_command: true,
    },
    TerminalSpec {
        id: "ghostty",
        name: "Ghostty",
        bin: "ghostty",
        dir_args: &["--working-directory={dir}"],
        exec_args: &["-e"],
        runs_command: true,
    },
    TerminalSpec {
        id: "macos-terminal",
        name: "Terminal",
        bin: "open",
        dir_args: &["-a", "Terminal", "{dir}"],
        exec_args: &[],
        runs_command: false,
    },
];

/// The terminal probe table for the current OS (runtime `cfg!`, see
/// [`editors`] for why).
fn terminals() -> &'static [TerminalSpec] {
    if cfg!(target_os = "windows") {
        TERMINALS_WINDOWS
    } else if cfg!(target_os = "macos") {
        TERMINALS_MACOS
    } else {
        TERMINALS_UNIX
    }
}

/// Probe the host for known editors/terminals + the xdg default editor
/// name. Spawns one `which` per table entry — call from the Settings
/// surface, not hot paths.
pub fn detect_system_apps() -> SystemAppsStatus {
    let editors = editors()
        .iter()
        .filter(|spec| command_exists(spec.bin))
        .map(|spec| SystemAppEntry {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
        })
        .collect();
    let terminals = terminals()
        .iter()
        .filter(|spec| command_exists(spec.bin))
        .map(|spec| SystemAppEntry {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
        })
        .collect();
    SystemAppsStatus {
        editors,
        terminals,
        system_editor_name: xdg_default_editor_name(),
    }
}

/// The desktop entry the host opens `text/plain` with, such as
/// "org.gnome.gedit.desktop", from `xdg-mime query default text/plain`.
fn xdg_default_text_handler() -> Option<String> {
    // xdg-mime is Linux/freedesktop only.
    if !cfg!(target_os = "linux") {
        return None;
    }
    let output = get_host_command("xdg-mime")
        .args(["query", "default", "text/plain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let desktop = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!desktop.is_empty()).then_some(desktop)
}

/// "org.gnome.gedit.desktop" → "gedit"; "code.desktop" → "code". Shown in
/// Settings as "System default (gedit)"; macOS and Windows have no
/// equivalent we surface (the dropdown just shows "System default").
fn xdg_default_editor_name() -> Option<String> {
    let desktop = xdg_default_text_handler()?;
    let stem = desktop.strip_suffix(".desktop").unwrap_or(&desktop);
    Some(stem.rsplit('.').next().unwrap_or(stem).to_string())
}

fn substitute(args: &[&str], placeholder: &str, value: &str) -> Vec<String> {
    args.iter()
        .map(|arg| arg.replace(placeholder, value))
        .collect()
}

/// Resolve a Windows program name to a full path so it can be spawned
/// directly (without a `cmd` wrapper). `CreateProcessW` only auto-appends
/// `.exe`, so a `where` lookup is needed to find `.cmd`/`.bat` shims such as
/// `code.cmd`. Names that already contain a path separator are returned
/// as-is; an unresolved name falls back to itself so the spawn surfaces the
/// real error.
fn resolve_windows_program(bin: &str) -> String {
    if bin.contains('\\') || bin.contains('/') {
        return bin.to_string();
    }
    let mut probe = Command::new("where");
    probe.arg(bin).hide_console_window();
    if let Ok(output) = probe.output() {
        if output.status.success() {
            if let Some(first) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
            {
                return first.to_string();
            }
        }
    }
    bin.to_string()
}

/// Whether the spawned host app may show a console window on Windows.
///
/// Everything CLAI launches is `Hidden` (GUI editors, `.cmd` shims,
/// `explorer.exe` — `CREATE_NO_WINDOW` never affects their GUI windows)
/// EXCEPT terminal launches, where the console window is exactly what the
/// user asked for (`cmd`/`powershell` fallbacks; `wt` draws its own window
/// either way). Not `#[cfg]`-gated so both variants compile on every
/// platform; on non-Windows the distinction is a no-op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HostWindow {
    /// Suppress the child's console window (see windows_console.rs).
    Hidden,
    /// Let the child create a visible console: it IS the launched terminal.
    Visible,
}

/// Spawn a host command detached (fire and forget). Under Flatpak the
/// working directory is forwarded with `--directory` (plain
/// `current_dir` would only move flatpak-spawn itself).
fn spawn_host_detached(
    bin: &str,
    args: &[String],
    dir: Option<&Path>,
    window: HostWindow,
) -> Result<(), String> {
    let mut command: Command;
    if is_flatpak() {
        command = Command::new("flatpak-spawn");
        if let Some(dir) = dir {
            command.arg(format!("--directory={}", dir.display()));
        }
        command.arg("--host").arg(bin);
        command.args(args);
    } else if cfg!(target_os = "windows") {
        // Spawn directly (no `cmd /C start`): routing untrusted workspace
        // paths through `cmd` lets path metacharacters (`& | < > ^ ( )`) be
        // parsed as commands. `CreateProcessW` only auto-appends `.exe`, so
        // resolve PATHEXT shims (`code` -> `code.cmd`) via `where`; Rust's std
        // then launches `.cmd`/`.bat` with hardened argument escaping.
        command = Command::new(resolve_windows_program(bin));
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        command.args(args);
    } else {
        command = Command::new(bin);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        command.args(args);
    }
    if window == HostWindow::Hidden {
        command.hide_console_window();
    }
    let child = command
        .spawn()
        .map_err(|e| format!("Failed to launch `{}`: {}", bin, e))?;
    // An agent can ask for a server the app starts, until it is reaped.
    let name = Path::new(bin).file_name().and_then(|name| name.to_str());
    let app = spawn_roots::record(
        Some(child.id()),
        StartedBy::App(name.unwrap_or(bin).to_string()),
    );
    // Fire-and-forget, but still reap: dropping the `Child` neither waits nor
    // kills on Unix, so a closed editor/terminal (or its `flatpak-spawn` host
    // proxy) would linger as a `<defunct>` zombie parented to us. A detached
    // thread blocks in `wait()` (no CPU) until the process exits, reaps it,
    // then exits itself.
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
        drop(app);
    });
    Ok(())
}

/// Split a custom template into (binary, args) with the placeholder
/// substituted. Whitespace-split on purpose: templates are simple
/// command lines, not shell scripts (no quoting/expansion surface).
fn parse_custom_template(
    template: &str,
    placeholder: &str,
    value: &str,
) -> Result<(String, Vec<String>), String> {
    let mut parts = template.split_whitespace();
    let bin = parts
        .next()
        .ok_or_else(|| "Custom command is empty.".to_string())?
        .to_string();
    let args: Vec<String> = parts.map(|p| p.replace(placeholder, value)).collect();
    Ok((bin, args))
}

/// Open `path` (file or directory) in the configured editor. Falls back
/// to the system default (`xdg-open`) when nothing is configured; the
/// caller sends a file to [`open_in_system_text_editor`] first in that case.
/// Terminal editors run inside the resolved terminal at the path's
/// directory.
pub fn open_in_editor(config: &SystemAppsConfig, path: &Path, is_dir: bool) -> Result<(), String> {
    let path_str = path.display().to_string();
    match config.editor.as_deref() {
        None | Some("system") => open_with_system(path),
        Some("custom") => {
            let template = config
                .editor_custom_command
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| "Custom editor command is not configured.".to_string())?;
            let (bin, args) = parse_custom_template(template, "{path}", &path_str)?;
            // Visible: a custom command may be a console editor (vim, hx…)
            // with no `in_terminal` flag to route it through a terminal —
            // hiding its console would leave it running invisibly. GUI custom
            // editors are unaffected either way; only `.cmd` shims of GUI
            // editors keep a brief flash, and those have probe-table entries.
            spawn_host_detached(&bin, &args, None, HostWindow::Visible)
        }
        Some(id) => {
            let spec = editors()
                .iter()
                .find(|spec| spec.id == id)
                .ok_or_else(|| format!("Unknown editor `{}` — re-select it in Settings.", id))?;
            let args = substitute(
                if is_dir {
                    spec.dir_args
                } else {
                    spec.file_args
                },
                "{path}",
                &path_str,
            );
            if spec.in_terminal {
                let dir = if is_dir {
                    path
                } else {
                    path.parent().unwrap_or(path)
                };
                let mut command = vec![spec.bin.to_string()];
                command.extend(args);
                run_in_terminal(config, dir, &command)
            } else {
                spawn_host_detached(spec.bin, &args, None, HostWindow::Hidden)
            }
        }
    }
}

/// Whether "Open in editor" is left to the system (the default) rather than
/// to an editor chosen in Settings.
pub fn uses_system_editor(config: &SystemAppsConfig) -> bool {
    matches!(config.editor.as_deref(), None | Some("system"))
}

/// The command that shows a file in the system's text editor on macOS
/// (`open -t`) and Windows (Notepad). An editor shows a file whatever it is
/// and never runs it. `None` on Linux, which asks the desktop instead.
fn system_text_editor_command(path: &str) -> Option<(String, Vec<String>)> {
    if cfg!(target_os = "macos") {
        Some(("open".to_string(), vec!["-t".to_string(), path.to_string()]))
    } else if cfg!(target_os = "windows") {
        // By its full path: a lookup by name would try the current folder
        // first, which can be a workspace.
        let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        Some((
            format!(r"{windows}\System32\notepad.exe"),
            vec![path.to_string()],
        ))
    } else {
        None
    }
}

/// Show the file `path` in the system's text editor, whatever its type, so
/// the system never runs it. `Ok(false)` when the host names no text editor
/// or cannot start one by name (Linux only): nothing was opened.
pub fn open_in_system_text_editor(path: &Path) -> Result<bool, String> {
    // A name the command line cannot carry exactly would open another file.
    let path_str = path
        .to_str()
        .ok_or_else(|| {
            format!(
                "{} is a file name CLAI cannot pass to other apps.",
                path.display()
            )
        })?
        .to_string();
    if let Some((bin, args)) = system_text_editor_command(&path_str) {
        return spawn_host_detached(&bin, &args, None, HostWindow::Hidden).map(|()| true);
    }
    // Linux: the desktop's handler for text/plain, started by its id. Unlike
    // `xdg-open`, this does not pick the app from the file's own type.
    let Some(handler) = xdg_default_text_handler() else {
        return Ok(false);
    };
    if !command_exists("gtk-launch") {
        return Ok(false);
    }
    spawn_host_detached("gtk-launch", &[handler, path_str], None, HostWindow::Hidden).map(|()| true)
}

/// Open `path` with the OS default application for its type: `xdg-open`
/// on Linux, `open` on macOS, and `explorer.exe <path>` on Windows.
pub fn open_with_system(path: &Path) -> Result<(), String> {
    let path_str = path.display().to_string();
    if cfg!(target_os = "macos") {
        spawn_host_detached("open", &[path_str], None, HostWindow::Hidden)
    } else if cfg!(target_os = "windows") {
        // `explorer.exe <path>` opens a file with its associated app or a
        // folder in Explorer. Spawned directly (not via `cmd`), so an
        // untrusted path cannot inject `cmd` metacharacters. explorer exits
        // non-zero even on success; the fire-and-forget reaper ignores it.
        spawn_host_detached("explorer.exe", &[path_str], None, HostWindow::Hidden)
    } else {
        spawn_host_detached("xdg-open", &[path_str], None, HostWindow::Hidden)
    }
}

/// Open a terminal at `dir`.
pub fn open_terminal(config: &SystemAppsConfig, dir: &Path) -> Result<(), String> {
    run_in_terminal(config, dir, &[])
}

/// Open the resolved terminal at `dir`, optionally running `command`
/// inside it (terminal editors). Resolution chain: explicit choice →
/// `xdg-terminal-exec` → `$TERMINAL` → first available probe entry.
fn run_in_terminal(
    config: &SystemAppsConfig,
    dir: &Path,
    command: &[String],
) -> Result<(), String> {
    let dir_str = dir.display().to_string();
    match config.terminal.as_deref() {
        Some("custom") => {
            let template = config
                .terminal_custom_command
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| "Custom terminal command is not configured.".to_string())?;
            let (bin, mut args) = parse_custom_template(template, "{dir}", &dir_str)?;
            args.extend_from_slice(command);
            return spawn_host_detached(&bin, &args, Some(dir), HostWindow::Visible);
        }
        Some(id) if id != "auto" => {
            let spec = terminals()
                .iter()
                .find(|spec| spec.id == id)
                .ok_or_else(|| format!("Unknown terminal `{}` — re-select it in Settings.", id))?;
            return spawn_terminal_spec(spec, &dir_str, dir, command);
        }
        _ => {}
    }

    // Auto chain. The xdg-terminal-exec / $TERMINAL conventions are
    // Linux-only; other platforms go straight to the probe table.
    if cfg!(target_os = "linux") && command_exists("xdg-terminal-exec") {
        return spawn_host_detached("xdg-terminal-exec", command, Some(dir), HostWindow::Visible);
    }
    if let Some(term) = std::env::var("TERMINAL")
        .ok()
        .filter(|_| cfg!(target_os = "linux"))
    {
        let term = term.trim().to_string();
        if !term.is_empty() && command_exists(&term) {
            // Use the probe entry's syntax when $TERMINAL is a known
            // terminal (matched by binary name); otherwise fall back to
            // the de-facto `-e` convention (xterm, urxvt, st, …).
            let basename = term.rsplit('/').next().unwrap_or(&term);
            if let Some(spec) = terminals().iter().find(|spec| spec.bin == basename) {
                return spawn_terminal_spec(spec, &dir_str, dir, command);
            }
            let mut args: Vec<String> = Vec::new();
            if !command.is_empty() {
                args.push("-e".to_string());
                args.extend_from_slice(command);
            }
            return spawn_host_detached(&term, &args, Some(dir), HostWindow::Visible);
        }
    }
    for spec in terminals() {
        // When an in-terminal command must run, skip terminals that only open
        // at a folder (cmd/PowerShell/Terminal.app) so we don't dead-end on
        // one when a capable terminal exists further down the list.
        if !command.is_empty() && !spec.runs_command {
            continue;
        }
        if command_exists(spec.bin) {
            return spawn_terminal_spec(spec, &dir_str, dir, command);
        }
    }
    Err("No terminal emulator found. Pick one in Settings → Applications.".to_string())
}

/// Build a probe-table terminal invocation: working-directory args, then
/// the exec introducer + command when one should run inside. Terminals with
/// empty `dir_args` (cmd/PowerShell/Terminal.app) receive the directory as
/// their spawned cwd instead, and decline to host an in-terminal command.
fn spawn_terminal_spec(
    spec: &TerminalSpec,
    dir_str: &str,
    dir: &Path,
    command: &[String],
) -> Result<(), String> {
    if !command.is_empty() && !spec.runs_command {
        return Err(format!(
            "{} can only open a terminal at a folder, not run an editor inside it. Install Windows Terminal (`wt`) or pick a terminal that supports it in Settings → Applications.",
            spec.name
        ));
    }
    let mut args = substitute(spec.dir_args, "{dir}", dir_str);
    if !command.is_empty() {
        args.extend(spec.exec_args.iter().map(|a| a.to_string()));
        args.extend_from_slice(command);
    }
    // Empty dir_args => the terminal takes no directory flag; apply the
    // directory as the spawned process's working directory instead.
    let cwd = if spec.dir_args.is_empty() {
        Some(dir)
    } else {
        None
    };
    spawn_host_detached(spec.bin, &args, cwd, HostWindow::Visible)
}

/// Resolve `rel_path` inside `root`, refusing anything that escapes it
/// (symlinks included — both sides are canonicalized). `None` resolves
/// to the root itself.
pub fn resolve_contained_path(root: &Path, rel_path: Option<&str>) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("Workspace root not accessible: {}", e))?;
    let Some(rel) = rel_path.filter(|r| !r.trim().is_empty()) else {
        return Ok(root);
    };
    let candidate = root.join(rel);
    let resolved = candidate
        .canonicalize()
        .map_err(|e| format!("Path not found: {}", e))?;
    if !resolved.starts_with(&root) {
        return Err("Path escapes the workspace root.".to_string());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_text_editor_is_a_text_editor_on_every_platform() {
        let command = system_text_editor_command("/w/deploy.sh");
        let path = "/w/deploy.sh".to_string();
        if cfg!(target_os = "macos") {
            assert_eq!(
                command,
                Some(("open".to_string(), vec!["-t".to_string(), path]))
            );
        } else if cfg!(target_os = "windows") {
            let (bin, args) = command.unwrap();
            // A full path, so no folder is searched for a program of that name.
            assert!(Path::new(&bin).is_absolute(), "{bin}");
            assert!(bin.ends_with(r"\System32\notepad.exe"), "{bin}");
            assert_eq!(args, vec![path]);
        } else {
            assert_eq!(command, None);
        }
    }

    #[test]
    fn only_no_choice_or_system_leaves_the_editor_to_the_system() {
        let with = |editor: Option<&str>| SystemAppsConfig {
            editor: editor.map(str::to_string),
            ..SystemAppsConfig::default()
        };
        assert!(uses_system_editor(&with(None)));
        assert!(uses_system_editor(&with(Some("system"))));
        assert!(!uses_system_editor(&with(Some("code"))));
        assert!(!uses_system_editor(&with(Some("custom"))));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_opened_app_is_recorded_until_it_is_reaped() {
        let app = StartedBy::App("sleep".to_string());
        spawn_host_detached("sleep", &["3".to_string()], None, HostWindow::Visible).unwrap();
        let pids = spawn_roots::started_by(&app);
        assert_eq!(pids.len(), 1, "{pids:?}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(spawn_roots::started_by(&app), pids, "while the app runs");
        assert!(
            spawn_roots::eventually(|| spawn_roots::started_by(&app).is_empty()).await,
            "gone once reaped"
        );
    }

    #[test]
    fn substitute_replaces_placeholder() {
        assert_eq!(
            substitute(&["--goto", "{path}"], "{path}", "/tmp/x.rs"),
            vec!["--goto".to_string(), "/tmp/x.rs".to_string()]
        );
    }

    #[test]
    fn custom_template_parses_bin_and_args() {
        let (bin, args) = parse_custom_template("code --goto {path}", "{path}", "/w/f.md").unwrap();
        assert_eq!(bin, "code");
        assert_eq!(args, vec!["--goto".to_string(), "/w/f.md".to_string()]);
    }

    #[test]
    fn custom_template_rejects_empty() {
        assert!(parse_custom_template("   ", "{path}", "x").is_err());
    }

    #[test]
    fn contained_path_resolves_root_and_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/f.txt"), "x").unwrap();

        let root = resolve_contained_path(dir.path(), None).unwrap();
        assert_eq!(root, dir.path().canonicalize().unwrap());

        let file = resolve_contained_path(dir.path(), Some("sub/f.txt")).unwrap();
        assert!(file.ends_with("sub/f.txt"));
    }

    #[test]
    fn contained_path_refuses_escape() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_contained_path(dir.path(), Some("../outside")).is_err());
        assert!(resolve_contained_path(dir.path(), Some("../../etc/passwd")).is_err());
    }

    #[test]
    fn unknown_editor_id_errors() {
        let config = SystemAppsConfig {
            editor: Some("emacs-on-a-toaster".to_string()),
            ..Default::default()
        };
        let err = open_in_editor(&config, Path::new("/tmp"), true).unwrap_err();
        assert!(err.contains("Unknown editor"), "{err}");
    }

    #[test]
    fn terminal_editors_are_flagged() {
        for id in ["nvim", "vim", "helix"] {
            let spec = editors().iter().find(|spec| spec.id == id).unwrap();
            assert!(spec.in_terminal, "{id} must run inside a terminal");
        }
        let code = editors().iter().find(|spec| spec.id == "vscode").unwrap();
        assert!(!code.in_terminal);
    }

    #[test]
    fn terminal_spec_invocation_includes_exec_introducer() {
        // gnome-terminal: dir flag, `--`, then the command.
        let spec = TERMINALS_UNIX
            .iter()
            .find(|spec| spec.id == "gnome-terminal")
            .unwrap();
        let mut args = substitute(spec.dir_args, "{dir}", "/w");
        args.extend(spec.exec_args.iter().map(|a| a.to_string()));
        args.extend_from_slice(&["nvim".to_string(), "/w/f.md".to_string()]);
        assert_eq!(
            args,
            vec!["--working-directory=/w", "--", "nvim", "/w/f.md"]
        );

        // kitty: command appended directly, no introducer.
        let spec = TERMINALS_UNIX
            .iter()
            .find(|spec| spec.id == "kitty")
            .unwrap();
        assert!(spec.exec_args.is_empty());
    }

    #[test]
    fn platform_probe_tables_are_nonempty() {
        // The selected table for the build target must never be empty, so the
        // Settings dropdowns always offer at least one concrete app.
        assert!(!editors().is_empty());
        assert!(!terminals().is_empty());
    }

    #[test]
    fn windows_editor_table_has_guaranteed_and_common_entries() {
        let ids: Vec<&str> = EDITORS_WINDOWS.iter().map(|s| s.id).collect();
        // notepad is always present on Windows, guaranteeing a non-empty list.
        assert!(ids.contains(&"notepad"), "{ids:?}");
        assert!(ids.contains(&"vscode"), "{ids:?}");
        // Terminal editors stay flagged so they route through a terminal.
        for id in ["nvim", "vim", "helix"] {
            let spec = EDITORS_WINDOWS.iter().find(|s| s.id == id).unwrap();
            assert!(spec.in_terminal, "{id} must run inside a terminal");
        }
    }

    #[test]
    fn windows_terminal_table_offers_windows_terminal() {
        let wt = TERMINALS_WINDOWS.iter().find(|s| s.id == "wt").unwrap();
        let args = substitute(wt.dir_args, "{dir}", "C:\\work");
        assert_eq!(args, vec!["-d".to_string(), "C:\\work".to_string()]);
    }

    #[test]
    fn windows_terminal_table_has_always_present_fallbacks() {
        let ids: Vec<&str> = TERMINALS_WINDOWS.iter().map(|s| s.id).collect();
        // cmd + PowerShell are always present, so "open terminal" never
        // dead-ends on stock Windows 10 where `wt` may be missing.
        assert!(ids.contains(&"cmd"), "{ids:?}");
        assert!(ids.contains(&"powershell"), "{ids:?}");
        // wt hosts in-terminal editors; the fallbacks only open at a folder
        // (empty dir_args => cwd is applied at spawn time).
        let wt = TERMINALS_WINDOWS.iter().find(|s| s.id == "wt").unwrap();
        assert!(wt.runs_command);
        for id in ["cmd", "powershell"] {
            let spec = TERMINALS_WINDOWS.iter().find(|s| s.id == id).unwrap();
            assert!(!spec.runs_command, "{id} must not host a command");
            assert!(spec.dir_args.is_empty(), "{id} opens at cwd, no dir flag");
        }
    }

    #[test]
    fn macos_terminal_table_includes_terminal_app() {
        let term = TERMINALS_MACOS
            .iter()
            .find(|s| s.id == "macos-terminal")
            .unwrap();
        // Terminal.app is invisible to `which`, so it is launched via `open -a`.
        assert_eq!(term.bin, "open");
        let args = substitute(term.dir_args, "{dir}", "/work");
        assert_eq!(args, vec!["-a", "Terminal", "/work"]);
        assert!(!term.runs_command);
    }

    #[test]
    fn fallback_terminal_rejects_in_terminal_command() {
        // A folder-only terminal must refuse to host an editor command
        // (rather than route an untrusted path through it) with clear guidance.
        let spec = TerminalSpec {
            id: "cmd",
            name: "Command Prompt",
            bin: "cmd",
            dir_args: &[],
            exec_args: &[],
            runs_command: false,
        };
        let err =
            spawn_terminal_spec(&spec, "/w", Path::new("/w"), &["nvim".to_string()]).unwrap_err();
        assert!(err.contains("only open a terminal at a folder"), "{err}");
    }

    #[test]
    fn resolve_windows_program_passes_through_explicit_paths() {
        // Names with a separator are spawned as-is (no `where` lookup), so this
        // is safe to assert off-Windows.
        assert_eq!(
            resolve_windows_program("C:\\Program Files\\Git\\bin\\bash.exe"),
            "C:\\Program Files\\Git\\bin\\bash.exe"
        );
        assert_eq!(resolve_windows_program("/usr/bin/code"), "/usr/bin/code");
    }
}
