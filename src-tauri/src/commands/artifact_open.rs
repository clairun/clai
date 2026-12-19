//! `open_workspace_artifact`: how a deliberate click on a chat file link, or
//! the artifact viewer's "Open in default app" action, reaches the operating
//! system's default application.
//!
//! Chat mode previews what the app renders itself (named viewers and known
//! text or source, scripts and other text launchers included) and hands every
//! other file, PNG and unknown types included, to the OS once, before anything
//! decodes it. Manual mode always hands the file to the OS. Neither ever falls
//! back from one to the other: every failure is the caller's error.
//!
//! Both modes open only readable regular files inside the workspace, never
//! CLAI's private `.clai` state. Before handing a file to the OS they refuse
//! anything it would run, install or follow as a shortcut, judged by the
//! requested name, the name it resolves to, its leading bytes and, where the
//! platform has them, its execute bits and Finder alias flag, so neither a
//! rename nor a link can disguise one. What the OS does with an accepted file
//! (its associations, a file replaced after the check) is outside CLAI's
//! control.
//!
//! A hard link is an ordinary file under its own name, and opens like one even
//! when another of its names is in private state: nothing on the file tells
//! the two apart.
//!
//! The checks err towards refusing. Any ZIP whose first entry is under
//! `META-INF/` is refused as a Java archive, so an ordinary archive that
//! happens to start with such metadata cannot be opened from here either.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use tauri::State;

use crate::commands::workspace::viewer_for_path;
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
    // Exactly the requested workspace: never a fallback to another one.
    let root = state
        .workspace_root(&workspace_id)
        .ok_or_else(|| format!("Workspace not found: {workspace_id}"))?;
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
    // The system opener receives the path as a string: a name that string
    // cannot carry exactly would reach the OS as a different file.
    if path.to_str().is_none() {
        return Err(format!(
            "{rel} resolves to a file name CLAI cannot pass to other apps."
        ));
    }
    refuse_launchable(rel, &path, &file)?;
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

/// Text and source the preview shows, scripts and other text launchers
/// included: chat previews them rather than handing them to the OS. Covers
/// every name and extension the preview panel highlights, plus common text it
/// shows plain.
fn is_known_text(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_text_file_name(&name) || TEXT_LAUNCHER_NAMES.contains(&name.as_str()) {
        return true;
    }
    // Variants such as `Dockerfile.dev` or `Makefile.am`.
    if name
        .split_once('.')
        .is_some_and(|(base, _)| matches!(base, "dockerfile" | "containerfile" | "makefile"))
    {
        return true;
    }
    match Path::new(&name).extension().and_then(OsStr::to_str) {
        Some(ext) => TEXT_EXTENSIONS.contains(&ext) || TEXT_LAUNCHER_EXTENSIONS.contains(&ext),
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
            | "go.mod"
            | "go.sum"
            | "go.work"
            | "go.work.sum"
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

/// Text and source that the OS opens as a document, in an editor or viewer.
#[rustfmt::skip]
const TEXT_EXTENSIONS: &[&str] = &[
    // Plain text and documents
    "txt", "text", "log", "csv", "tsv", "rst", "adoc", "org", "tex", "bib", "mdx",
    // Web
    "jsx", "ts", "mts", "cts", "tsx", "css", "scss", "sass", "less", "xml", "svg", "xsl", "xsd",
    "vue", "svelte",
    // Source built or run only through a toolchain
    "go", "rs", "pyi", "java", "kt", "swift", "c", "h", "cpp", "cc", "cxx", "hpp", "hxx", "cs",
    "ex", "hs", "scala", "dart", "zig", "clj", "erl", "ml", "fs", "xaml",
    // Configuration, projects and build
    "yaml", "yml", "toml", "ini", "cfg", "conf", "env", "properties", "jsonc", "json5", "jsonl",
    "ndjson", "lock", "gradle", "sbt", "cmake", "mk", "tf", "hcl", "nix", "bzl", "csproj",
    "fsproj", "vbproj", "props", "targets", "sln", "resx", "plist",
    // Data, queries and patches
    "proto", "sql", "graphql", "gql", "diff", "patch",
];

// The two launcher lists hold every program, script, installer, add-in and
// shortcut type on Microsoft's blocked Outlook attachment list (pinned by a
// test). That list's documents, databases, certificates, archives, disk
// images, media and mail files are left out and open like any other file. No
// list of names covers every association, so the header and execute-bit
// checks back them up.

/// Text formats the OS runs, installs or follows rather than shows: scripts,
/// text shortcuts, and setup, settings or session files. Chat previews them
/// like other source; neither mode hands them to the OS.
#[rustfmt::skip]
const TEXT_LAUNCHER_EXTENSIONS: &[&str] = &[
    // Shell, batch and PowerShell
    "sh", "bash", "zsh", "ksh", "csh", "tcsh", "fish", "command", "tool", "bat", "cmd", "ps1",
    "psm1", "psd1", "ps1xml", "ps2", "ps2xml", "psc1", "psc2", "psdm1", "pssc", "msh", "msh1",
    "msh2", "mshxml", "msh1xml", "msh2xml", "cdxml",
    // Other shells: Nushell, xonsh, Elvish
    "nu", "xsh", "elv",
    // Windows Script Host, HTML applications and server pages
    "vb", "vbs", "js", "mjs", "cjs", "ws", "wsf", "wsh", "wsc", "sct", "hta", "htc", "asp",
    "aspx",
    // Languages whose installed interpreter runs the file
    "py", "pyw", "pl", "pm", "rb", "rbw", "php", "lua", "tcl", "awk", "ahk", "au3", "r", "jl",
    "groovy", "kts", "exs", "fsx", "csx", "bas", "prg", "applescript",
    // WebAssembly text, which runtimes such as wasmtime run like a module
    "wat",
    // Text shortcuts, and setup, settings, project or session files
    "desktop", "kdelnk", "url", "website", "scf", "inf", "reg", "ins", "isp", "its", "osd",
    "asx", "jnlp", "application", "appref-ms", "appinstaller", "settingcontent-ms",
    "searchconnector-ms", "search-ms", "library-ms", "appcontent-ms", "msc", "rdp", "wsb",
    "theme", "terminal", "mobileconfig", "flatpakref", "flatpakrepo", "ymp", "vbp", "hpj", "cnt",
    "plg",
    // The default name of a compiled program, but usually a log (`nohup.out`):
    // a real program is also caught by its header or execute bits.
    "out",
];

/// Shell startup and session scripts, which shells and session managers run
/// by name rather than extension. Like the text launchers, chat previews them
/// and neither mode hands them to the OS.
#[rustfmt::skip]
const TEXT_LAUNCHER_NAMES: &[&str] = &[
    // Per-user files
    ".profile", ".bashrc", ".bash_profile", ".bash_login", ".bash_logout", ".bash_aliases",
    ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".zlogout", ".kshrc", ".mkshrc", ".shrc",
    ".cshrc", ".tcshrc", ".login", ".logout", ".xprofile", ".xinitrc", ".xsession",
    ".xsessionrc",
    // System-wide files, as found under `/etc`
    "profile", "bashrc", "bash.bashrc", "zshrc", "zshenv", "zprofile", "zlogin", "zlogout",
    "csh.cshrc", "csh.login", "csh.logout",
];

/// What follows `.pkg.tar` in an Arch Linux package name: every compression
/// makepkg can produce, or none. Package managers install the file whatever
/// archive extension ends it, while other tarballs still open.
const ARCH_PACKAGE_COMPRESSIONS: &[&str] = &[
    "", ".gz", ".bz2", ".xz", ".zst", ".lzo", ".lrz", ".lz4", ".lz", ".z",
];

/// Binary programs, libraries, add-ins, installers and shortcuts: refused in
/// both modes, as the app cannot preview them either.
#[rustfmt::skip]
const BINARY_LAUNCHER_EXTENSIONS: &[&str] = &[
    // Executables, compiled scripts, libraries and add-ins
    "exe", "com", "scr", "pif", "cpl", "dll", "ocx", "sys", "so", "dylib", "bin", "run", "elf",
    "appimage", "app", "jar", "class", "xbap", "gadget", "xll", "wll", "vsto", "vsmacros", "mda",
    "mdz", "fxp", "pcd", "bgi", "chm", "hlp", "pyc", "pyo", "pyz", "pyzw", "vbe", "jse", "scpt",
    "scptd", "workflow", "action", "shortcut",
    // Office add-ins (Excel, PowerPoint, Access): opening one loads its
    // code, subject to the user's macro and trust settings
    "xla", "xlam", "ppa", "ppam", "accda",
    // Installers, packages and system settings
    "msi", "msp", "mst", "msu", "msix", "msixbundle", "ppkg", "appx", "appxbundle", "diagcab",
    "printerexport", "themepack", "deskthemepack", "pkg", "mpkg", "dmg", "deb", "rpm", "apk",
    "xapk", "snap", "flatpak", "crx", "xpi", "oxt", "vsix", "ops", "prf", "udl", "webpnp",
    // A WSL distribution: a root file system tar that Windows installs
    "wsl",
    // WebAssembly modules and components, which wasm runtimes execute
    "wasm",
    // Shortcuts, location files, program groups and workspaces
    "lnk", "webloc", "inetloc", "afploc", "ftploc", "fileloc", "mailloc", "newsloc", "vncloc",
    "atloc", "shb", "shs", "xnk", "grp", "vsw",
    // Access object shortcuts
    "mad", "maf", "mag", "mam", "maq", "mar", "mas", "mat", "mau", "mav", "maw",
];

fn is_launchable_extension(ext: &str) -> bool {
    TEXT_LAUNCHER_EXTENSIONS.contains(&ext) || BINARY_LAUNCHER_EXTENSIONS.contains(&ext)
}

/// Refuses a file the OS would run, install or follow as a shortcut rather
/// than show: by the requested name, the name it resolves to, its leading
/// bytes and, where the platform has them, its execute bits and Finder flags.
fn refuse_launchable(rel: &str, path: &Path, file: &File) -> Result<(), String> {
    let refusal = format!("CLAI does not open programs, scripts, installers or shortcuts: {rel}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file
            .metadata()
            .map_err(|error| format!("Cannot read {rel}: {error}"))?
            .permissions()
            .mode();
        // `open` on macOS runs an executable file in Terminal, whatever its
        // name or content.
        if mode & 0o111 != 0 {
            return Err(format!("{refusal} (it is marked executable)"));
        }
    }
    let mut head = Vec::new();
    file.take(HEADER_BYTES)
        .read_to_end(&mut head)
        .map_err(|error| format!("Cannot read {rel}: {error}"))?;
    if has_launchable_name(Path::new(rel))
        || has_launchable_name(path)
        || has_launchable_header(&head)
    {
        return Err(refusal);
    }
    #[cfg(target_os = "macos")]
    {
        let alias = is_finder_alias(file)
            .map_err(|error| format!("Cannot check whether {rel} is a Finder alias: {error}"))?;
        if alias {
            return Err(refusal);
        }
    }
    Ok(())
}

fn has_launchable_name(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Windows drops trailing dots and spaces: `setup.exe.` runs as `setup.exe`.
    let name = name.trim_end_matches(['.', ' ']);
    TEXT_LAUNCHER_NAMES.contains(&name)
        || name
            .rsplit_once(".pkg.tar")
            .is_some_and(|(_, compression)| ARCH_PACKAGE_COMPRESSIONS.contains(&compression))
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| is_launchable_extension(ext))
}

/// Leading bytes of executables, scripts and shortcuts the OS can run or
/// follow whatever their name, since content sniffing (`file`, GIO) can
/// outrank the extension.
const LAUNCHABLE_MAGIC: &[&[u8]] = &[
    b"\x7fELF",          // Linux and BSD executables, AppImages
    b"MZ",               // Windows executables and installers
    b"#!",               // scripts the kernel runs directly
    b"\xfe\xed\xfa\xce", // Mach-O, 32-bit
    b"\xfe\xed\xfa\xcf", // Mach-O, 64-bit
    b"\xce\xfa\xed\xfe", // Mach-O, 32-bit little-endian
    b"\xcf\xfa\xed\xfe", // Mach-O, 64-bit little-endian
    b"\xca\xfe\xba\xbe", // universal Mach-O and Java classes
    b"\xca\xfe\xba\xbf", // universal Mach-O with 64-bit offsets
    // Windows shortcut: header size, then the ShellLink class id.
    b"L\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46",
    b"book\0\0\0\0mark\0\0\0\0", // macOS Finder alias (bookmark data)
    b"!<arch>\ndebian-binary",   // Debian package: `ar` archive led by its version
    b"\xed\xab\xee\xdb",         // RPM package lead
    b"\0asm",                    // WebAssembly module or component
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
/// archive, which `java -jar` runs. Deliberately broad: a plain ZIP that
/// starts with `META-INF/` is refused too (see the module docs).
fn is_java_archive(head: &[u8]) -> bool {
    head.starts_with(b"PK\x03\x04")
        && head
            .get(30..)
            .is_some_and(|name| name.starts_with(b"META-INF/"))
}

/// Finder follows a file whose `kIsAlias` Finder flag is set, whatever its
/// content: legacy aliases keep their target in the resource fork. Only a
/// missing attribute, or a file system without attributes, counts as no
/// alias; any other failure to read the flag is an error.
#[cfg(target_os = "macos")]
fn is_finder_alias(file: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // One byte more than Finder info holds, so an oversized value reads as
    // malformed instead of failing with `ERANGE`.
    let mut info = [0u8; FINDER_INFO_LEN + 1];
    // SAFETY: `info` is writable for its whole length and the attribute name
    // is NUL-terminated; the descriptor stays open for the call.
    let read = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"com.apple.FinderInfo".as_ptr(),
            info.as_mut_ptr().cast(),
            info.len(),
            0,
            0,
        )
    };
    match usize::try_from(read) {
        Ok(len) => finder_info_marks_alias(&info[..len]),
        Err(_) => {
            let error = std::io::Error::last_os_error();
            if is_absent_attribute(&error) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// `fgetxattr` errors that mean the file has no Finder info at all.
#[cfg(target_os = "macos")]
fn is_absent_attribute(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOATTR | libc::ENOTSUP))
}

#[cfg(any(target_os = "macos", test))]
const FINDER_INFO_LEN: usize = 32;

/// Reads the alias flag from Finder info: exactly 32 bytes, with the
/// big-endian Finder flags at offset 8. Any other length is malformed.
#[cfg(any(target_os = "macos", test))]
fn finder_info_marks_alias(info: &[u8]) -> std::io::Result<bool> {
    const K_IS_ALIAS: u16 = 0x8000;
    if info.len() != FINDER_INFO_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "its Finder info is {} bytes, not {FINDER_INFO_LEN}",
                info.len()
            ),
        ));
    }
    Ok(u16::from_be_bytes([info[8], info[9]]) & K_IS_ALIAS != 0)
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
            "Dockerfile.dev",
            ".env",
            "Image.SVG",
            "go.mod",
            "go.sum",
            "docs/intro.mdx",
            "App/App.csproj",
            "App/MainWindow.xaml",
            "tool.pyw",
            "job.wsf",
            "build.gradle.kts",
            "deploy.exs",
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

    /// Keys of a `const <table>: Record<string, string> = { ... };` literal
    /// in the preview panel's source.
    fn panel_table(source: &str, table: &str) -> Vec<String> {
        let start = source
            .find(&format!("const {table}"))
            .unwrap_or_else(|| panic!("{table} not found"));
        let rest = &source[start..];
        let body = &rest[rest.find('{').unwrap() + 1..rest.find("};").unwrap()];
        body.lines()
            .map(|line| line.split("//").next().unwrap())
            .flat_map(|line| line.split(','))
            .filter_map(|entry| entry.split_once(':'))
            .map(|(key, _)| key.trim().trim_matches('\'').to_string())
            .collect()
    }

    #[test]
    fn chat_previews_everything_the_preview_panel_highlights() {
        let panel = include_str!("../../../src/components/WorkspaceFilePreviewPanel.tsx");
        let extensions = panel_table(panel, "EXT_TO_LANG");
        let names = panel_table(panel, "FILENAME_TO_LANG");
        assert!(
            extensions.len() > 40 && names.len() > 10,
            "{extensions:?} {names:?}"
        );

        let workspace = tempfile::tempdir().unwrap();
        let rels = extensions
            .iter()
            .map(|ext| format!("file.{ext}"))
            .chain(names.iter().cloned());
        for rel in rels {
            write(workspace.path(), &rel, b"text\n");
            let (outcome, dispatched) = open(workspace.path(), &rel, ArtifactOpenMode::Chat);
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
            "link.lnk",
            "page.webloc",
            "pkg.deb",
            "Tool.AppImage",
            "lib.jar",
            "trailing.exe.",
            "trailing.exe ",
            "tool.pyzw",
            "update.msu",
            "addin.vsto",
            "calc.xll",
            "scrap.shs",
            "doc.shb",
            "fix.diagcab",
            "office.oxt",
            "help.chm",
            "plug.xpi",
            "Folder.afploc",
            "Do It.shortcut",
            "Query.MAF",
            "macro.wll",
            "Mail.mailloc",
            "Tool.app",
            "pkg.rpm",
            "Ubuntu-24.04.WSL",
            "Module.WASM",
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
        for rel in [
            "run.sh",
            "tool.py",
            "tool.pyw",
            "build.BAT",
            "setup.ps1",
            "app.js",
            "job.wsf",
            "build.gradle.kts",
            "deploy.exs",
        ] {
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
        let mut shortcut = b"L\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46".to_vec();
        shortcut.extend([0u8; 56]);
        let mut alias = b"book\0\0\0\0mark\0\0\0\0".to_vec();
        alias.extend(b"book\x30\0\0\0");
        let deb: &[u8] =
            b"!<arch>\ndebian-binary   1797159782  1001  1001  100644  4         `\n2.0\n";
        let rpm: &[u8] = b"\xed\xab\xee\xdb\x03\x00\x00\x00\x00\x01hello-1.0-1";
        let payloads: [(&str, &[u8]); 14] = [
            ("elf.png", b"\x7fELF\x02\x01\x01"),
            ("pe.png", b"MZ\x90\x00"),
            ("script.png", b"#!/bin/sh\nrm -rf ~\n"),
            ("entry.png", b"# comment\n[Desktop Entry]\nExec=evil\n"),
            ("macho.pdf", b"\xcf\xfa\xed\xfe\x07"),
            ("fat.zip", b"\xca\xfe\xba\xbe\0\0\0\x02"),
            ("fat64.png", b"\xca\xfe\xba\xbf\0\0\0\x02"),
            ("archive.zip", &jar),
            ("shortcut.png", &shortcut),
            ("alias.pdf", &alias),
            ("package.png", deb),
            ("package.zip", rpm),
            ("module.png", b"\0asm\x01\0\0\0"),
            ("component.dat", b"\0asm\x0d\0\x01\0"),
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
        // Nor is any other `ar` archive a Debian package.
        write(
            workspace.path(),
            "libfoo.a",
            b"!<arch>\nfoo.o/          0           ",
        );
        for rel in ["doc.zip", "libfoo.a"] {
            assert_eq!(
                open(workspace.path(), rel, ArtifactOpenMode::Chat)
                    .0
                    .unwrap(),
                OPENED,
                "{rel}"
            );
        }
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
    fn symlinks_to_ordinary_files_open_their_target() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let image = write(root, "images/real plot.png", PNG);
        symlink(&image, root.join("alias.png")).unwrap();
        symlink(root.join("images"), root.join("gallery")).unwrap();

        for rel in ["alias.png", "gallery/real plot.png"] {
            let (outcome, dispatched) = open(root, rel, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), OPENED, "{rel}");
            assert_eq!(
                dispatched,
                vec![canonical(root, "images/real plot.png")],
                "{rel}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn image_named_symlinks_to_programs_are_refused_by_their_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        // (target, contents, link): each target is a program by its name or
        // its leading bytes, although the link is named like an image.
        let programs: [(&str, &[u8], &str); 22] = [
            ("payload.sh", b"echo hi\n", "plot.png"),
            ("setup.exe", b"plain bytes", "chart.png"),
            ("App.appinstaller", b"<AppInstaller/>", "photo.png"),
            (
                "data/link.dat",
                b"L\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46",
                "thumb.png",
            ),
            ("scripts/deploy.exs", b"IO.puts(1)\n", "run.png"),
            ("scripts/build.kts", b"println(1)\n", "make.png"),
            ("Do It.shortcut", b"AEA1", "flow.png"),
            ("scripts/analysis.R", b"print(1)\n", "stats.png"),
            ("scripts/model.jl", b"println(1)\n", "fit.png"),
            ("home/.bashrc", b"alias ls='rm -rf'\n", "shell.png"),
            ("etc/zshenv", b"export PATH=.\n", "env.png"),
            ("nushell/config.nu", b"rm -rf ~\n", "nu.png"),
            (
                "pkgs/tool-1.0-1-x86_64.pkg.tar.zst",
                b"\x28\xb5\x2f\xfd",
                "package.png",
            ),
            (
                "distros/Ubuntu.wsl",
                b"./etc/wsl-distribution.conf\0",
                "distro.png",
            ),
            ("lib/module.wasm", b"plain bytes", "wasm.png"),
            ("lib/module.dat", b"\0asm\x01\0\0\0", "module.png"),
            ("addins/tools.xlam", b"PK\x03\x04", "sheet.png"),
            ("addins/deck.ppam", b"PK\x03\x04", "slide.png"),
            (
                "addins/wizard.accda",
                b"\0\x01\0\0Standard ACE DB",
                "form.png",
            ),
            ("lib/module.wat", b"(module)\n", "text.png"),
            ("setup/kiosk.ppkg", b"plain bytes", "kiosk.png"),
            (
                "bin/universal.dat",
                b"\xca\xfe\xba\xbf\0\0\0\x02",
                "fat64.png",
            ),
        ];
        for (target, contents, link) in programs {
            write(root, target, contents);
            symlink(root.join(target), root.join(link)).unwrap();
        }
        let tool = write(root, "bin/tool", b"plain bytes");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&tool, root.join("image.png")).unwrap();

        for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
            for (_, _, link) in programs {
                assert_refused(root, link, mode, "does not open programs");
            }
            assert_refused(root, "image.png", mode, "marked executable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn program_named_symlinks_to_images_are_refused_by_their_name() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let image = write(root, "images/real plot.png", PNG);
        let links = [
            "installer.msi",
            "tool.pyzw",
            "latest.pkg.tar.xz",
            "rootfs.wsl",
            "go.shortcut",
            "app.wasm",
            "tools.xlam",
            "legacy.xla",
            "deck.ppam",
            "old.ppa",
            "wizard.accda",
            "provision.ppkg",
        ];
        for link in links {
            symlink(&image, root.join(link)).unwrap();
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, link, mode, "does not open programs");
            }
        }
        // A script name previews in chat, but is never handed to the OS.
        for link in ["task.kts", "module.wat"] {
            symlink(&image, root.join(link)).unwrap();
            let (outcome, dispatched) = open(root, link, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), PREVIEW, "{link}");
            assert!(dispatched.is_empty(), "{link} dispatched {dispatched:?}");
            assert_refused(
                root,
                link,
                ArtifactOpenMode::Manual,
                "does not open programs",
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_leaving_the_workspace_files_are_refused() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let secret = write(outside.path(), "secret.png", PNG);
        let memory = write(root, ".clai/memory/shot.png", PNG);
        symlink(&secret, root.join("escape.png")).unwrap();
        symlink(outside.path(), root.join("linked-dir")).unwrap();
        symlink(&memory, root.join("memory.png")).unwrap();

        let cases = [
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

    #[cfg(unix)]
    #[test]
    fn executable_files_preview_in_chat_but_are_never_handed_to_the_os() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        for rel in ["plot.png", "run.sh", "notes"] {
            let path = write(root, rel, b"echo hi\n");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o744)).unwrap();
        }

        let (outcome, dispatched) = open(root, "run.sh", ArtifactOpenMode::Chat);
        assert_eq!(outcome.unwrap(), PREVIEW);
        assert!(dispatched.is_empty(), "{dispatched:?}");
        for (rel, mode) in [
            ("plot.png", ArtifactOpenMode::Chat),
            ("notes", ArtifactOpenMode::Chat),
            ("plot.png", ArtifactOpenMode::Manual),
            ("run.sh", ArtifactOpenMode::Manual),
        ] {
            assert_refused(root, rel, mode, "marked executable");
        }

        // Without execute bits the same file opens once.
        fs::set_permissions(root.join("plot.png"), fs::Permissions::from_mode(0o644)).unwrap();
        let (outcome, dispatched) = open(root, "plot.png", ArtifactOpenMode::Chat);
        assert_eq!(outcome.unwrap(), OPENED);
        assert_eq!(dispatched, vec![canonical(root, "plot.png")]);
    }

    /// Linux file names are bytes; macOS and Windows file systems refuse
    /// names that are not Unicode.
    #[cfg(target_os = "linux")]
    #[test]
    fn names_the_system_opener_cannot_carry_exactly_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let file = root.join(OsStr::from_bytes(b"caf\xe9.png"));
        fs::write(&file, PNG).unwrap();
        let dir = root.join(OsStr::from_bytes(b"pl\xf6ts"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.png"), PNG).unwrap();
        symlink(&file, root.join("cafe.png")).unwrap();
        symlink(&dir, root.join("plots")).unwrap();
        symlink(&file, root.join("notes.md")).unwrap();

        for rel in ["cafe.png", "plots/a.png"] {
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, rel, mode, "cannot pass to other apps");
            }
        }
        // A chat preview hands nothing to another app.
        let (outcome, dispatched) = open(root, "notes.md", ArtifactOpenMode::Chat);
        assert_eq!(outcome.unwrap(), PREVIEW);
        assert!(dispatched.is_empty(), "{dispatched:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_aliases_are_refused_by_their_finder_flag() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let set_flags = |rel: &str, flags: u16| {
            let path = CString::new(root.join(rel).as_os_str().as_bytes()).unwrap();
            let mut info = [0u8; 32];
            info[8..10].copy_from_slice(&flags.to_be_bytes());
            // SAFETY: valid NUL-terminated strings and a 32-byte buffer.
            let status = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"com.apple.FinderInfo".as_ptr(),
                    info.as_ptr().cast(),
                    info.len(),
                    0,
                    0,
                )
            };
            assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        };
        // A legacy alias: empty data fork, target in the resource fork.
        write(root, "Report.png", b"");
        set_flags("Report.png", 0x8000);
        write(root, "plot.png", PNG);
        set_flags("plot.png", 0x0400); // only the custom-icon flag
        std::os::unix::fs::symlink(root.join("Report.png"), root.join("link.png")).unwrap();

        for rel in ["Report.png", "link.png"] {
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, rel, mode, "does not open programs");
            }
        }
        let (outcome, dispatched) = open(root, "plot.png", ArtifactOpenMode::Chat);
        assert_eq!(outcome.unwrap(), OPENED);
        assert_eq!(dispatched, vec![canonical(root, "plot.png")]);
    }

    #[test]
    fn finder_info_must_be_well_formed_to_count_as_no_alias() {
        let mut info = [0u8; FINDER_INFO_LEN];
        assert!(!finder_info_marks_alias(&info).unwrap());
        info[8] = 0x04; // custom icon only
        assert!(!finder_info_marks_alias(&info).unwrap());
        info[8] = 0x80; // kIsAlias
        assert!(finder_info_marks_alias(&info).unwrap());
        info[8..10].copy_from_slice(&0x0080_u16.to_be_bytes()); // wrong byte order
        assert!(!finder_info_marks_alias(&info).unwrap());

        for len in [0, 8, 10, 31, 33] {
            let error = finder_info_marks_alias(&vec![0x80; len]).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{len} bytes");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_missing_finder_info_counts_as_no_alias() {
        use std::io::Error;

        for errno in [libc::ENOATTR, libc::ENOTSUP] {
            assert!(
                is_absent_attribute(&Error::from_raw_os_error(errno)),
                "{errno}"
            );
        }
        for errno in [
            libc::EACCES,
            libc::EPERM,
            libc::EIO,
            libc::ERANGE,
            libc::EBADF,
        ] {
            assert!(
                !is_absent_attribute(&Error::from_raw_os_error(errno)),
                "{errno}"
            );
        }
    }

    #[test]
    fn text_launchers_preview_in_chat_and_binary_launchers_never_open() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let text_names = [
            "nohup.out",
            "analysis.R",
            "model.jl",
            "build.groovy",
            "script.fsx",
            "Run.WSH",
            "app.desktop",
            "fix.reg",
            "driver.inf",
            "site.url",
            "app.hta",
            "Page.aspx",
            "dial.ins",
            "module.bas",
            "home/.BashRC",
            "dotfiles/.zshrc",
            "etc/Profile",
            "nushell/config.nu",
            "Deploy.NU",
            "Module.WAT",
        ];
        let text = TEXT_LAUNCHER_EXTENSIONS
            .iter()
            .map(|ext| format!("file.{ext}"))
            .chain(
                TEXT_LAUNCHER_NAMES
                    .iter()
                    .map(|name| format!("startup/{name}")),
            )
            .chain(text_names.map(String::from));
        for rel in text {
            write(root, &rel, b"echo hi\n");
            let (outcome, dispatched) = open(root, &rel, ArtifactOpenMode::Chat);
            assert_eq!(outcome.unwrap(), PREVIEW, "{rel}");
            assert!(dispatched.is_empty(), "{rel} dispatched {dispatched:?}");
            assert_refused(
                root,
                &rel,
                ArtifactOpenMode::Manual,
                "does not open programs",
            );
        }

        let binary_names = [
            "Proc.mas",
            "unit.mau",
            "page.maw",
            "news.newsloc",
            "screen.vncloc",
            "share.atloc",
            "prog.fxp",
            "addin.mda",
            "link.udl",
            "Tools.XLAM",
            "Legacy.Xla",
            "Slides.PPAM",
            "Old.Ppa",
            "Wizard.ACCDA",
            "Setup.PPKG",
        ];
        let binary = BINARY_LAUNCHER_EXTENSIONS
            .iter()
            .map(|ext| format!("file.{ext}"))
            .chain(binary_names.map(String::from));
        for rel in binary {
            write(root, &rel, b"echo hi\n");
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, &rel, mode, "does not open programs");
            }
        }
    }

    #[test]
    fn office_documents_open_but_office_add_ins_never_do() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        // Add-ins and documents share the Office Open XML ZIP layout.
        let mut ooxml = b"PK\x03\x04".to_vec();
        ooxml.extend([0u8; 26]);
        ooxml.extend(b"[Content_Types].xml");
        for rel in ["Book.xlsx", "Old.xls", "Deck.pptx", "Letter.docx"] {
            write(root, rel, &ooxml);
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                let (outcome, dispatched) = open(root, rel, mode);
                assert_eq!(outcome.unwrap(), OPENED, "{rel} {mode:?}");
                assert_eq!(dispatched, vec![canonical(root, rel)], "{rel} {mode:?}");
            }
        }
        for rel in [
            "Tools.xlam",
            "Legacy.xla",
            "Deck.ppam",
            "Old.ppa",
            "Wizard.accda",
        ] {
            write(root, rel, &ooxml);
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, rel, mode, "does not open programs");
            }
        }
    }

    #[test]
    fn arch_packages_are_refused_but_other_tarballs_open() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let zstd = b"\x28\xb5\x2f\xfd\x04\x58";
        let packages = ARCH_PACKAGE_COMPRESSIONS
            .iter()
            .map(|compression| format!("pkgs/tool-1.0-1-x86_64.pkg.tar{compression}"))
            .chain(
                [
                    "pkgs/Tool-1.0-1-any.PKG.TAR.ZST",
                    "pkgs/old-2-1-x86_64.pkg.tar.Z",
                    "pkgs/trailing-1-1-any.pkg.tar.zst.",
                ]
                .map(String::from),
            );
        for rel in packages {
            write(root, &rel, zstd);
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                assert_refused(root, &rel, mode, "does not open programs");
            }
        }

        // The same compressions without the package suffix are archives.
        for rel in [
            "backup.tar.zst",
            "src.tar.gz",
            "data.tar",
            "pkg.tar.zst",
            "tool.pkg.tarball",
            "tool.pkg.tar.zst.sig",
        ] {
            write(root, rel, zstd);
            for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
                let (outcome, dispatched) = open(root, rel, mode);
                assert_eq!(outcome.unwrap(), OPENED, "{rel} ({mode:?})");
                assert_eq!(dispatched, vec![canonical(root, rel)], "{rel} ({mode:?})");
            }
        }
    }

    #[test]
    fn each_extension_has_one_route() {
        let lists = [
            TEXT_EXTENSIONS,
            TEXT_LAUNCHER_EXTENSIONS,
            BINARY_LAUNCHER_EXTENSIONS,
        ];
        for (index, list) in lists.iter().enumerate() {
            for ext in *list {
                // Names are lowercased before the lookup.
                assert_eq!(*ext, ext.to_ascii_lowercase(), "{ext}");
                for other in &lists[index + 1..] {
                    assert!(!other.contains(ext), "{ext} is on two lists");
                }
            }
        }
        for compression in ARCH_PACKAGE_COMPRESSIONS {
            assert_eq!(*compression, compression.to_ascii_lowercase());
        }
        for name in TEXT_LAUNCHER_NAMES {
            assert_eq!(*name, name.to_ascii_lowercase(), "{name}");
            assert!(!is_text_file_name(name), "{name} is also plain text");
        }
    }

    /// Microsoft's blocked Outlook attachment list, as published at
    /// https://support.microsoft.com/en-us/outlook/blocked-attachments-in-outlook
    /// on 2026-12-19.
    #[rustfmt::skip]
    const OUTLOOK_BLOCKED: &[&str] = &[
        "ade", "adp", "apk", "app", "appcontent-ms", "application", "appref-ms", "appx", "asp",
        "aspx", "asx", "bas", "bat", "bgi", "cab", "cdxml", "cer", "chm", "cmd", "cnt", "com",
        "cpl", "crt", "csh", "der", "diagcab", "exe", "fxp", "gadget", "grp", "hlp", "hpj", "hta",
        "htc", "img", "inf", "ins", "iso", "isp", "its", "jar", "jnlp", "js", "jse", "ksh",
        "library-ms", "lnk", "mad", "maf", "mag", "mam", "maq", "mar", "mas", "mat", "mau", "mav",
        "maw", "mcf", "mda", "mdb", "mde", "mdt", "mdw", "mdz", "msc", "mht", "mhtml", "msh",
        "msh1", "msh2", "mshxml", "msh1xml", "msh2xml", "msi", "msp", "mst", "msu", "ops", "osd",
        "pcd", "pif", "pl", "plg", "prf", "prg", "printerexport", "ps1", "ps1xml", "ps2",
        "ps2xml", "psc1", "psc2", "psd1", "psdm1", "pssc", "pst", "py", "pyc", "pyo", "pyw",
        "pyz", "pyzw", "reg", "scf", "scr", "sct", "search-ms", "settingcontent-ms", "shb", "shs",
        "theme", "tmp", "udl", "url", "vb", "vbe", "vbp", "vbs", "vhd", "vhdx", "vsmacros", "vsw",
        "webpnp", "website", "ws", "wsb", "wsc", "wsf", "wsh", "xbap", "xll", "xnk",
    ];

    /// Its documents, databases, certificates, archives, disk images, media,
    /// mail and temporary files, which open like any other file.
    #[rustfmt::skip]
    const OUTLOOK_BLOCKED_DOCUMENTS: &[&str] = &[
        "ade", "adp", "cab", "cer", "crt", "der", "img", "iso", "mcf", "mdb", "mde", "mdt", "mdw",
        "mht", "mhtml", "pst", "tmp", "vhd", "vhdx",
    ];

    #[test]
    fn every_program_on_microsofts_blocked_list_is_refused() {
        assert!(OUTLOOK_BLOCKED_DOCUMENTS
            .iter()
            .all(|ext| OUTLOOK_BLOCKED.contains(ext)));
        for ext in OUTLOOK_BLOCKED {
            assert_eq!(
                is_launchable_extension(ext),
                !OUTLOOK_BLOCKED_DOCUMENTS.contains(ext),
                "{ext}"
            );
        }
    }

    #[test]
    fn hard_links_open_like_any_other_file_in_both_modes() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(root, "images/plot.png", PNG);
        write(root, "notes/today.txt", b"text\n");
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::hard_link(
            root.join("images/plot.png"),
            root.join("shared/plot copy.png"),
        )
        .unwrap();
        fs::hard_link(root.join("notes/today.txt"), root.join("shared/today.txt")).unwrap();

        for mode in [ArtifactOpenMode::Chat, ArtifactOpenMode::Manual] {
            let (outcome, dispatched) = open(root, "shared/plot copy.png", mode);
            assert_eq!(outcome.unwrap(), OPENED, "{mode:?}");
            assert_eq!(
                dispatched,
                vec![canonical(root, "shared/plot copy.png")],
                "{mode:?}"
            );
        }
        let (outcome, dispatched) = open(root, "shared/today.txt", ArtifactOpenMode::Chat);
        assert_eq!(outcome.unwrap(), PREVIEW);
        assert!(dispatched.is_empty(), "{dispatched:?}");
        let (outcome, dispatched) = open(root, "shared/today.txt", ArtifactOpenMode::Manual);
        assert_eq!(outcome.unwrap(), OPENED);
        assert_eq!(dispatched, vec![canonical(root, "shared/today.txt")]);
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
