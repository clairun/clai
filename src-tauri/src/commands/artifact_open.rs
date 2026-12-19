//! `open_workspace_artifact`: how a deliberate click on a chat file link, or
//! the artifact viewer's "Open in default app" action, reaches the operating
//! system's default application.
//!
//! Chat mode previews what the app renders itself (named viewers and known
//! text or source, scripts included) and hands every other file, PNG and
//! unknown types included, to the OS once, before anything decodes it. Manual
//! mode always hands the file to the OS. Neither ever falls back from one to
//! the other: every failure is the caller's error.
//!
//! Both modes open only readable regular files inside the workspace, never
//! CLAI's private `.clai` state, and refuse anything the OS would run,
//! install or follow as a shortcut, judged by the requested name, the name it
//! resolves to and its leading bytes, so neither a rename nor a link can
//! disguise one. What the OS does with an accepted file (its associations, a
//! file replaced after the check) is outside CLAI's control.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use tauri::State;

use crate::commands::workspace::{resolve_workspace_descriptor, viewer_for_path};
use crate::system_apps;
use crate::AppState;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ArtifactOpenMode {
    /// A deliberate click (or key press) on a file link in chat.
    Chat,
    /// The artifact viewer's explicit "Open in default app" action.
    Manual,
}

/// The caller shows the file in the app's own preview; nothing was launched.
const PREVIEW: &str = "preview";
/// The file was handed to the OS default application.
const OPENED: &str = "opened";

/// Bytes read to recognise an executable, script, shortcut or Java archive
/// behind an innocent name.
const HEADER_BYTES: u64 = 4096;

/// Opens the workspace file `path` (relative to the workspace root) for a
/// user action. Returns `"preview"` or `"opened"`; see the module docs.
#[tauri::command]
pub async fn open_workspace_artifact(
    workspace_id: String,
    path: String,
    mode: ArtifactOpenMode,
    state: State<'_, AppState>,
) -> Result<String, String> {
    // An empty id would otherwise resolve to whichever workspace sorts first.
    if workspace_id.trim().is_empty() {
        return Err("No workspace was given.".to_string());
    }
    let root = resolve_workspace_descriptor(state.inner(), Some(workspace_id))?
        .root_path
        .ok_or_else(|| "This workspace has no filesystem root.".to_string())?;
    open_artifact(&root, &path, mode, system_apps::open_with_system).map(str::to_string)
}

fn open_artifact(
    root: &Path,
    rel: &str,
    mode: ArtifactOpenMode,
    dispatch: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<&'static str, String> {
    let (path, file) = resolve_artifact(root, rel)?;
    if mode == ArtifactOpenMode::Chat && previews_in_app(Path::new(rel)) {
        return Ok(PREVIEW);
    }
    refuse_launchable(rel, &path, file)?;
    dispatch(&path)?;
    Ok(OPENED)
}

/// Resolves `rel` to a readable regular file of the workspace at `root`,
/// returning its canonical path and an open handle.
fn resolve_artifact(root: &Path, rel: &str) -> Result<(PathBuf, File), String> {
    if rel.trim().is_empty() {
        return Err("No file was given.".to_string());
    }
    let relative = Path::new(rel);
    for component in relative.components() {
        match component {
            Component::Normal(name) if is_private_name(name) => return Err(private_error(rel)),
            Component::Normal(_) | Component::CurDir => {}
            // `..`, a root or a drive prefix: only workspace-relative paths.
            _ => return Err(format!("{rel} is not a path inside the workspace.")),
        }
    }

    let root = root
        .canonicalize()
        .map_err(|error| format!("The workspace folder is not accessible: {error}"))?;
    let resolved = root
        .join(relative)
        .canonicalize()
        .map_err(|error| format!("Cannot open {rel}: {error}"))?;
    let inside = resolved
        .strip_prefix(&root)
        .map_err(|_| format!("{rel} resolves outside the workspace."))?;
    if inside
        .components()
        .any(|component| matches!(component, Component::Normal(name) if is_private_name(name)))
    {
        return Err(private_error(rel));
    }

    let metadata =
        fs::metadata(&resolved).map_err(|error| format!("Cannot open {rel}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{rel} is not a regular file."));
    }
    let file = open_for_read(&resolved).map_err(|error| format!("Cannot read {rel}: {error}"))?;
    Ok((resolved, file))
}

fn open_for_read(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    // A file swapped for a FIFO after the regular-file check must not block.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    options.open(path)
}

/// CLAI's own state, memories included, at any depth. Any letter case: a
/// case-insensitive filesystem resolves `.CLAI` to `.clai`.
fn is_private_name(name: &OsStr) -> bool {
    name.eq_ignore_ascii_case(".clai")
}

fn private_error(rel: &str) -> String {
    format!("{rel} is in CLAI's private workspace state.")
}

/// Whether chat shows `path` in the app instead of the OS: a named viewer
/// (markdown, HTML, JSON, charts…) or text and source the app recognises.
fn previews_in_app(path: &Path) -> bool {
    match viewer_for_path(path).as_str() {
        "external" => false,
        // `viewer_for_path` calls every unrecognised extension "text".
        "text" => is_known_text(path),
        _ => true,
    }
}

/// Text and source the preview shows, scripts included: chat previews a
/// script rather than handing it to the OS.
fn is_known_text(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_text_file_name(&name) {
        return true;
    }
    match Path::new(&name).extension().and_then(OsStr::to_str) {
        Some(ext) => is_text_extension(ext),
        // A dotfile such as `.env` or `.npmrc`.
        None => name.starts_with('.'),
    }
}

fn is_text_file_name(name: &str) -> bool {
    matches!(
        name,
        "authors"
            | "changelog"
            | "codeowners"
            | "containerfile"
            | "contributing"
            | "copying"
            | "dockerfile"
            | "gemfile"
            | "gnumakefile"
            | "jenkinsfile"
            | "justfile"
            | "license"
            | "licence"
            | "makefile"
            | "notice"
            | "procfile"
            | "rakefile"
            | "readme"
            | "todo"
            | "vagrantfile"
    )
}

fn is_text_extension(ext: &str) -> bool {
    matches!(
        ext,
        // Plain text and documents
        "txt" | "text" | "log" | "csv" | "tsv" | "rst" | "adoc" | "org" | "tex" | "bib"
        // Web
            | "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "css" | "scss"
            | "sass" | "less" | "xml" | "svg" | "xsl" | "xsd" | "vue" | "svelte"
        // Source
            | "go" | "rs" | "py" | "pyi" | "rb" | "java" | "kt" | "kts" | "swift" | "c" | "h"
            | "cpp" | "cc" | "cxx" | "hpp" | "hxx" | "cs" | "php" | "lua" | "ex" | "exs" | "hs"
            | "scala" | "dart" | "zig" | "r" | "jl" | "clj" | "erl" | "ml"
        // Shell and scripts
            | "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" | "ps1" | "psm1" | "psd1" | "bat"
            | "cmd" | "vbs" | "pl" | "pm" | "tcl" | "awk" | "applescript" | "command"
        // Configuration and build
            | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "env" | "properties" | "jsonc"
            | "json5" | "jsonl" | "ndjson" | "lock" | "gradle" | "cmake" | "mk" | "tf" | "hcl"
            | "nix" | "bzl"
        // Data, queries and patches
            | "proto" | "sql" | "graphql" | "gql" | "diff" | "patch"
    )
}

/// Refuses a file the OS would run, install or follow as a shortcut rather
/// than show: by the requested name, the name it resolves to and its
/// leading bytes.
fn refuse_launchable(rel: &str, path: &Path, file: File) -> Result<(), String> {
    let mut head = Vec::new();
    file.take(HEADER_BYTES)
        .read_to_end(&mut head)
        .map_err(|error| format!("Cannot read {rel}: {error}"))?;
    if has_launchable_extension(Path::new(rel))
        || has_launchable_extension(path)
        || has_launchable_header(&head)
    {
        return Err(format!(
            "CLAI does not open programs, scripts, installers or shortcuts: {rel}"
        ));
    }
    Ok(())
}

fn has_launchable_extension(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Windows drops trailing dots and spaces: `setup.exe.` runs as `setup.exe`.
    let name = name.trim_end_matches(['.', ' ']);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| is_launchable_extension(ext))
}

fn is_launchable_extension(ext: &str) -> bool {
    matches!(
        ext,
        // Executables and libraries
        "exe" | "com" | "scr" | "pif" | "cpl" | "msc" | "dll" | "ocx" | "sys" | "so" | "dylib"
            | "bin" | "run" | "out" | "elf" | "appimage" | "jar" | "class" | "jnlp" | "xbap"
            | "application" | "appref-ms" | "gadget"
        // Installers, packages and system settings
            | "msi" | "msp" | "mst" | "msix" | "msixbundle" | "appx" | "appxbundle" | "pkg"
            | "mpkg" | "dmg" | "deb" | "rpm" | "apk" | "xapk" | "snap" | "flatpak"
            | "flatpakref" | "flatpakrepo" | "crx" | "xpi" | "vsix" | "mobileconfig" | "reg"
            | "inf"
        // Shortcuts
            | "desktop" | "lnk" | "url" | "webloc" | "inetloc" | "website" | "scf" | "fileloc"
            | "settingcontent-ms" | "searchconnector-ms" | "library-ms"
        // Scripts
            | "sh" | "bash" | "zsh" | "ksh" | "csh" | "tcsh" | "fish" | "command" | "tool"
            | "bat" | "cmd" | "ps1" | "psm1" | "psd1" | "ps1xml" | "vb" | "vbs" | "vbe" | "js"
            | "mjs" | "cjs" | "jse" | "wsf" | "wsh" | "wsc" | "sct" | "hta" | "py" | "pyw"
            | "pyc" | "pyz" | "pl" | "pm" | "rb" | "php" | "lua" | "tcl" | "awk" | "ahk" | "au3"
            | "applescript" | "scpt" | "scptd" | "workflow" | "action" | "terminal"
    )
}

/// Leading bytes of executables and scripts the OS can run whatever their
/// name, since content sniffing (`file`, GIO) can outrank the extension.
const LAUNCHABLE_MAGIC: &[&[u8]] = &[
    b"\x7fELF",          // Linux and BSD executables, AppImages
    b"MZ",               // Windows executables and installers
    b"#!",               // scripts the kernel runs directly
    b"\xfe\xed\xfa\xce", // Mach-O, 32-bit
    b"\xfe\xed\xfa\xcf", // Mach-O, 64-bit
    b"\xce\xfa\xed\xfe", // Mach-O, 32-bit little-endian
    b"\xcf\xfa\xed\xfe", // Mach-O, 64-bit little-endian
    b"\xca\xfe\xba\xbe", // universal Mach-O and Java classes
];

fn has_launchable_header(head: &[u8]) -> bool {
    LAUNCHABLE_MAGIC.iter().any(|magic| head.starts_with(magic))
        || is_java_archive(head)
        || head
            .windows(DESKTOP_ENTRY.len())
            .any(|window| window == DESKTOP_ENTRY)
}

const DESKTOP_ENTRY: &[u8] = b"[Desktop Entry]";

/// A ZIP whose first entry is under `META-INF/` is a Java (or Android)
/// archive, which `java -jar` runs.
fn is_java_archive(head: &[u8]) -> bool {
    head.starts_with(b"PK\x03\x04")
        && head
            .get(30..)
            .is_some_and(|name| name.starts_with(b"META-INF/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn write(root: &Path, rel: &str, body: &[u8]) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    /// Runs the command's core with a recording dispatcher; returns the
    /// outcome and every path handed to the OS.
    fn open(
        root: &Path,
        rel: &str,
        mode: ArtifactOpenMode,
    ) -> (Result<&'static str, String>, Vec<PathBuf>) {
        let mut dispatched = Vec::new();
        let outcome = open_artifact(root, rel, mode, |path| {
            dispatched.push(path.to_path_buf());
            Ok(())
        });
        (outcome, dispatched)
    }

    fn assert_refused(root: &Path, rel: &str, mode: ArtifactOpenMode, expected: &str) {
        let (outcome, dispatched) = open(root, rel, mode);
        let error = outcome.expect_err(rel);
        assert!(error.contains(expected), "{rel} ({mode:?}): {error}");
        assert!(
            dispatched.is_empty(),
            "{rel} ({mode:?}) dispatched {dispatched:?}"
        );
    }

    fn canonical(root: &Path, rel: &str) -> PathBuf {
        root.join(rel).canonicalize().unwrap()
    }

    #[test]
    fn mode_deserializes_from_the_frontend_names_only() {
        assert_eq!(
            serde_json::from_str::<ArtifactOpenMode>("\"chat\"").unwrap(),
            ArtifactOpenMode::Chat
        );
        assert_eq!(
            serde_json::from_str::<ArtifactOpenMode>("\"manual\"").unwrap(),
            ArtifactOpenMode::Manual
        );
        assert!(serde_json::from_str::<ArtifactOpenMode>("\"system\"").is_err());
    }

    #[test]
    fn chat_opens_a_png_with_spaces_and_upper_case_once() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "plots/My Plot.PNG", PNG);

        let (outcome, dispatched) = open(
            workspace.path(),
            "plots/My Plot.PNG",
            ArtifactOpenMode::Chat,
        );

        assert_eq!(outcome.unwrap(), OPENED);
        assert_eq!(
            dispatched,
            vec![canonical(workspace.path(), "plots/My Plot.PNG")]
        );
    }

    #[test]
    fn chat_opens_unknown_types_without_decoding_them() {
        let workspace = tempfile::tempdir().unwrap();
        // Not UTF-8: a text decode of either would fail.
        write(workspace.path(), "data.xyz", b"\xff\xfe\x00binary");
        write(workspace.path(), "notes", b"\xff\xfe\x00binary");

        for rel in ["data.xyz", "notes"] {
            let (outcome, dispatched) = open(workspace.path(), rel, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), OPENED, "{rel}");
            assert_eq!(dispatched, vec![canonical(workspace.path(), rel)], "{rel}");
        }
    }

    #[test]
    fn chat_previews_named_viewers_and_text_including_scripts() {
        let workspace = tempfile::tempdir().unwrap();
        let rels = [
            "report.md",
            "page.html",
            "chart.vl.json",
            "board.dashboard.json",
            "data.json",
            "notes.canvas",
            "src/main.rs",
            "run.sh",
            "setup.ps1",
            "build.bat",
            "Makefile",
            ".env",
            "Image.SVG",
        ];
        for rel in rels {
            write(workspace.path(), rel, b"#!/bin/sh\nexec something\n");
        }
        // Malformed or oversized files still preview: the preview reports
        // its own error, and chat never falls back to the OS.
        write(workspace.path(), "broken.json", b"{\xff");
        let huge = vec![0xff_u8; 300_000];
        write(workspace.path(), "huge.txt", &huge);

        for rel in rels.into_iter().chain(["broken.json", "huge.txt"]) {
            let (outcome, dispatched) = open(workspace.path(), rel, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), PREVIEW, "{rel}");
            assert!(dispatched.is_empty(), "{rel} dispatched {dispatched:?}");
        }
    }

    #[test]
    fn manual_opens_previewable_and_unsupported_files() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "report.md", b"# Report\n");
        write(workspace.path(), "plot.png", PNG);

        for rel in ["report.md", "plot.png"] {
            let (outcome, dispatched) = open(workspace.path(), rel, ArtifactOpenMode::Manual);
            assert_eq!(outcome.unwrap(), OPENED, "{rel}");
            assert_eq!(dispatched, vec![canonical(workspace.path(), rel)], "{rel}");
        }
    }

    #[test]
    fn launchable_names_are_refused_in_both_modes() {
        let workspace = tempfile::tempdir().unwrap();
        let binaries = [
            "setup.EXE",
            "Install Me.msi",
            "app.desktop",
            "link.lnk",
            "site.url",
            "page.webloc",
            "pkg.deb",
            "Tool.AppImage",
            "lib.jar",
            "trailing.exe.",
            "trailing.exe ",
        ];
        for rel in binaries {
            write(workspace.path(), rel, b"plain bytes");
            assert_refused(
                workspace.path(),
                rel,
                ArtifactOpenMode::Chat,
                "does not open programs",
            );
            assert_refused(
                workspace.path(),
                rel,
                ArtifactOpenMode::Manual,
                "does not open programs",
            );
        }
        // Scripts preview in chat, but are never handed to the OS.
        for rel in ["run.sh", "tool.py", "build.BAT", "setup.ps1", "app.js"] {
            write(workspace.path(), rel, b"echo hi\n");
            assert_refused(
                workspace.path(),
                rel,
                ArtifactOpenMode::Manual,
                "does not open programs",
            );
        }
    }

    #[test]
    fn launchable_content_behind_an_innocent_name_is_refused() {
        let workspace = tempfile::tempdir().unwrap();
        let mut jar = b"PK\x03\x04".to_vec();
        jar.extend([0u8; 26]);
        jar.extend(b"META-INF/MANIFEST.MF");
        let payloads: [(&str, &[u8]); 7] = [
            ("elf.png", b"\x7fELF\x02\x01\x01"),
            ("pe.png", b"MZ\x90\x00"),
            ("script.png", b"#!/bin/sh\nrm -rf ~\n"),
            ("entry.png", b"# comment\n[Desktop Entry]\nExec=evil\n"),
            ("macho.pdf", b"\xcf\xfa\xed\xfe\x07"),
            ("fat.zip", b"\xca\xfe\xba\xbe\0\0\0\x02"),
            ("archive.zip", &jar),
        ];
        for (rel, body) in payloads {
            write(workspace.path(), rel, body);
            assert_refused(
                workspace.path(),
                rel,
                ArtifactOpenMode::Chat,
                "does not open programs",
            );
            assert_refused(
                workspace.path(),
                rel,
                ArtifactOpenMode::Manual,
                "does not open programs",
            );
        }

        // A plain ZIP is not a Java archive.
        let mut zip = b"PK\x03\x04".to_vec();
        zip.extend([0u8; 26]);
        zip.extend(b"[Content_Types].xml");
        write(workspace.path(), "doc.zip", &zip);
        assert_eq!(
            open(workspace.path(), "doc.zip", ArtifactOpenMode::Chat)
                .0
                .unwrap(),
            OPENED
        );
    }

    #[test]
    fn paths_outside_the_workspace_files_are_refused() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "secret.png", PNG);
        write(workspace.path(), ".clai/memory/notes.md", b"# memory");
        write(workspace.path(), ".clai/images/shot.png", PNG);
        write(workspace.path(), "nested/.clai/state.png", PNG);
        write(workspace.path(), "plots/a.png", PNG);
        let absolute_inside = workspace.path().join("plots/a.png");
        let absolute_outside = outside.path().join("secret.png");

        let cases = [
            ("", "No file was given"),
            ("   ", "No file was given"),
            ("../secret.png", "not a path inside the workspace"),
            ("plots/../../secret.png", "not a path inside the workspace"),
            (
                absolute_inside.to_str().unwrap(),
                "not a path inside the workspace",
            ),
            (
                absolute_outside.to_str().unwrap(),
                "not a path inside the workspace",
            ),
            (".clai/memory/notes.md", "private workspace state"),
            (".clai/images/shot.png", "private workspace state"),
            (".CLAI/images/shot.png", "private workspace state"),
            ("nested/.clai/state.png", "private workspace state"),
            ("plots", "not a regular file"),
            ("plots/missing.png", "Cannot open"),
        ];
        for (rel, expected) in cases {
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(workspace.path(), rel, mode, expected);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_judged_by_their_target() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(outside.path(), "secret.png", PNG);
        write(root, "images/real plot.png", PNG);
        write(root, "payload.sh", b"echo hi\n");
        write(root, "setup.exe", b"plain bytes");
        write(root, ".clai/memory/shot.png", PNG);
        symlink(root.join("images/real plot.png"), root.join("alias.png")).unwrap();
        symlink(root.join("payload.sh"), root.join("plot.png")).unwrap();
        symlink(root.join("setup.exe"), root.join("chart.png")).unwrap();
        symlink(outside.path().join("secret.png"), root.join("escape.png")).unwrap();
        symlink(outside.path(), root.join("linked-dir")).unwrap();
        symlink(root.join(".clai/memory/shot.png"), root.join("memory.png")).unwrap();
        symlink(root.join("images"), root.join("gallery")).unwrap();
        symlink(
            root.join("images/real plot.png"),
            root.join("installer.msi"),
        )
        .unwrap();

        // A link to an ordinary file inside the workspace opens its target.
        for rel in ["alias.png", "gallery/real plot.png"] {
            let (outcome, dispatched) = open(root, rel, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), OPENED, "{rel}");
            assert_eq!(
                dispatched,
                vec![canonical(root, "images/real plot.png")],
                "{rel}"
            );
        }

        let cases = [
            ("plot.png", "does not open programs"),
            ("chart.png", "does not open programs"),
            ("installer.msi", "does not open programs"),
            ("escape.png", "resolves outside the workspace"),
            ("linked-dir/secret.png", "resolves outside the workspace"),
            ("memory.png", "private workspace state"),
        ];
        for (rel, expected) in cases {
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, rel, mode, expected);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_and_special_files_are_refused() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let fifo = root.join("pipe.png");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
            assert_refused(root, "pipe.png", mode, "not a regular file");
        }

        let locked = write(root, "locked.png", PNG);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads through any permission bits; nothing to prove there.
        if File::open(&locked).is_err() {
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, "locked.png", mode, "Cannot read");
            }
        }
    }

    #[test]
    fn a_dispatch_failure_is_the_result() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "plot.png", PNG);

        let mut calls = 0;
        let outcome = open_artifact(workspace.path(), "plot.png", ArtifactOpenMode::Chat, |_| {
            calls += 1;
            Err("Failed to launch `xdg-open`: not found".to_string())
        });

        assert_eq!(
            outcome.unwrap_err(),
            "Failed to launch `xdg-open`: not found"
        );
        assert_eq!(calls, 1);
    }
}
