#![cfg_attr(all(test, not(target_os = "macos")), allow(dead_code))]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::process::Command;

use super::runner::{prepare_stdio, run_spawned_child};
use super::{
    SandboxCommand, SandboxCommandOutput, SandboxNetworkMode, SandboxPathAccess, SandboxPathGrant,
};

const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PathFilter {
    Literal(String),
    Subpath(String),
}

pub async fn run(mut command: SandboxCommand) -> Result<SandboxCommandOutput, String> {
    validate_profile_paths(&command)?;
    prune_missing_grants(&mut command);

    // Prefer the workspace's persistent scratch directory so files an agent
    // leaves in its temp dir survive until its next command. Only the
    // ephemeral fallback (used when scratch space is unavailable) is torn down
    // per command; the persistent one is reset, and idle siblings reclaimed, on
    // the workspace's first command of the app session (see `sandbox::scratch`).
    let (private_tmp, ephemeral) = match command.profile.scratch_tmp.clone() {
        Some(scratch) => (scratch, false),
        None => (
            create_private_tmp_dir(&command.profile.filesystem.workspace_root)?,
            true,
        ),
    };
    let profile = match seatbelt_profile(&command, &private_tmp) {
        Ok(profile) => profile,
        Err(error) => {
            cleanup_ephemeral_tmp_dir(&private_tmp, ephemeral);
            return Err(error);
        }
    };

    let mut argv = command.argv.iter();
    let program = argv
        .next()
        .ok_or_else(|| "Sandbox command argv cannot be empty".to_string())?;
    let mut child_command = Command::new(SANDBOX_EXEC_BIN);
    child_command
        .arg("-p")
        .arg(profile)
        .arg(program)
        .args(argv)
        .current_dir(&command.cwd)
        .env_clear();
    for (key, value) in command.profile.env.iter() {
        child_command.env(key, value);
    }
    child_command
        .env("TMPDIR", &private_tmp)
        .env("TMP", &private_tmp)
        .env("TEMP", &private_tmp);
    prepare_stdio(&mut child_command);

    let child = match child_command.spawn() {
        Ok(child) => child,
        Err(error) => {
            cleanup_ephemeral_tmp_dir(&private_tmp, ephemeral);
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(
                    "Sandboxed shell is unavailable: macOS sandbox-exec is not installed"
                        .to_string(),
                );
            }
            return Err(format!("Failed to start sandboxed shell: {}", error));
        }
    };

    let result = run_spawned_child(
        child,
        command.cwd,
        command.timeout_ms,
        command.max_output_chars,
        "Sandboxed shell command",
    )
    .await;
    cleanup_ephemeral_tmp_dir(&private_tmp, ephemeral);

    let output = result?;
    if looks_like_sandbox_exec_setup_failure(&output) {
        return Err(classify_sandbox_exec_failure(&output.stderr));
    }

    Ok(output)
}

fn validate_profile_paths(command: &SandboxCommand) -> Result<(), String> {
    if !command.profile.filesystem.workspace_root.is_dir() {
        return Err(format!(
            "Sandbox workspace does not exist or is not a directory: {}",
            command.profile.filesystem.workspace_root.display()
        ));
    }

    Ok(())
}

/// Drop path grants whose host path no longer exists before building the
/// seatbelt profile. A stale grant (e.g. an `always`-scoped grant to a
/// directory the user later deleted) must degrade to "that path is simply
/// absent inside the sandbox" — the same ENOENT an unsandboxed shell would
/// hit — instead of aborting EVERY sandboxed command for the agent. Pruning
/// can only ever REMOVE access, never widen it. Mirrors
/// `linux_bwrap::prune_missing_grants`.
fn prune_missing_grants(command: &mut SandboxCommand) {
    command.profile.filesystem.path_grants.retain(|grant| {
        let exists = grant.host_path.exists();
        if !exists {
            tracing::warn!(
                "Skipping filesystem path grant whose path no longer exists: {} — the \
                 sandbox launches without it. Remove the stale grant from agent \
                 settings to silence this warning.",
                grant.host_path.display()
            );
        }
        exists
    });
}

fn create_private_tmp_dir(workspace_root: &Path) -> Result<PathBuf, String> {
    let base = workspace_root.join(".clai").join("tmp");
    fs::create_dir_all(&base).map_err(|error| {
        format!(
            "Failed to create sandbox temp directory {}: {}",
            base.display(),
            error
        )
    })?;

    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = base.join(format!(
            "sandbox-{}-{}-{}",
            std::process::id(),
            nanos,
            attempt
        ));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Failed to create sandbox temp directory {}: {}",
                    dir.display(),
                    error
                ));
            }
        }
    }

    Err(format!(
        "Failed to create a unique sandbox temp directory under {}",
        base.display()
    ))
}

/// Remove the per-command temp dir, but only when it is the ephemeral
/// fallback. The persistent scratch directory must outlive the command — that
/// persistence is the entire point — so tearing it down here would silently
/// restore the per-command-wipe behaviour this replaced.
fn cleanup_ephemeral_tmp_dir(path: &Path, ephemeral: bool) {
    if !ephemeral {
        return;
    }
    if let Err(error) = fs::remove_dir_all(path) {
        tracing::warn!(
            "Failed to remove macOS sandbox temp directory {}: {}",
            path.display(),
            error
        );
    }
}

fn seatbelt_profile(command: &SandboxCommand, private_tmp: &Path) -> Result<String, String> {
    let mut read_filters = BTreeSet::new();
    let mut write_filters = BTreeSet::new();
    let mut metadata_filters = BTreeSet::new();

    add_default_filters(&mut read_filters, &mut write_filters, &mut metadata_filters)?;

    let workspace = &command.profile.filesystem.workspace_root;
    add_dir_filter(&mut read_filters, &mut metadata_filters, workspace)?;
    add_dir_filter(&mut write_filters, &mut metadata_filters, workspace)?;

    // Lenient, mirroring the Linux `--bind-try`: the temp dir is resolved when
    // the profile is built, and a hard error here would abort the whole command
    // if it disappeared in between (a second app instance resetting the same
    // workspace, or the user clearing it). Losing scratch must never take the
    // agent's shell down — the command simply runs without a usable temp dir,
    // exactly as it would on a host where TMPDIR pointed somewhere missing.
    if let Ok(tmp) = canonicalize_existing(private_tmp) {
        add_dir_filter(&mut read_filters, &mut metadata_filters, &tmp)?;
        add_dir_filter(&mut write_filters, &mut metadata_filters, &tmp)?;
    }

    if matches!(command.profile.network, SandboxNetworkMode::Host) {
        // `/etc/resolv.conf` -> `/private/var/run/resolv.conf`; the target
        // lives outside the `/private/etc` default, so name it exactly rather
        // than opening all of `/var/run`.
        add_literal_filter(
            &mut read_filters,
            &mut metadata_filters,
            Path::new("/private/var/run/resolv.conf"),
        )?;
        // libinfo connects to `/var/run/mDNSResponder`; namei must read the `/var` symlink.
        metadata_filters.insert(PathFilter::Literal("/var".to_string()));
    }

    // A member's craft lives outside the workspace.
    if let Some(memory) = command
        .profile
        .filesystem
        .memory
        .as_deref()
        .filter(|memory| !memory.starts_with(workspace))
    {
        add_dir_filter(&mut read_filters, &mut metadata_filters, memory)?;
        add_dir_filter(&mut write_filters, &mut metadata_filters, memory)?;
    }

    for grant in &command.profile.filesystem.path_grants {
        add_grant_filters(
            &mut read_filters,
            &mut write_filters,
            &mut metadata_filters,
            grant,
        )?;
    }

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow file-read-data (literal \"/\"))\n\
         (allow process*)\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n",
    );
    append_mach_lookup_rule(&mut profile, &command.profile.network);
    if matches!(command.profile.network, SandboxNetworkMode::Host) {
        profile.push_str("(allow network*)\n");
        profile.push_str(HOST_NETWORK_SYSTEM_SOCKET);
        profile.push('\n');
    }
    append_rule(&mut profile, "file-read-metadata", &metadata_filters);
    append_rule(&mut profile, "file-read*", &read_filters);
    append_rule(&mut profile, "file-write*", &write_filters);
    append_workspace_mask(&mut profile, command)?;
    append_read_only_state(&mut profile, command, private_tmp)?;
    append_hidden(&mut profile, command)?;
    // Renaming checks the directory itself, not the subtree it moves.
    // This deny must outlast even the write allow restoring a member's craft.
    let pinned = command
        .profile
        .filesystem
        .pinned
        .iter()
        .map(|path| path_literal(path))
        .collect::<Result<Vec<_>, _>>()?;
    append_path_rule(&mut profile, "deny file-write-unlink", "literal", &pinned);
    Ok(profile)
}

/// Workspace isolation: deny reading/writing the workspace *container* (e.g.
/// `~/.clai/workspaces`) so a broad `$HOME` allow can't expose sibling
/// workspaces, then re-expose the agent's own workspace (and any explicitly-
/// granted sibling) AFTER the deny. Seatbelt is last-match-wins, so the
/// re-expose rules must be emitted after the deny.
/// Metadata is intentionally left allowed so path traversal into the
/// re-exposed workspace still works. See `profile::workspace_mask`.
fn append_workspace_mask(profile: &mut String, command: &SandboxCommand) -> Result<(), String> {
    let Some(mask) = command.profile.filesystem.mask.as_deref() else {
        return Ok(());
    };
    profile.push_str("(deny file-read* file-write*\n  (subpath \"");
    profile.push_str(&path_literal(mask)?);
    profile.push_str("\")\n)\n");

    let mut read = Vec::new();
    let mut write = Vec::new();
    let workspace = &command.profile.filesystem.workspace_root;
    read.push(path_literal(workspace)?);
    write.push(path_literal(workspace)?);

    // The command's own PERSISTENT scratch dir. On Linux scratch is reached at
    // /tmp — a separate mount point — so the container tmpfs never affects its
    // owner. Seatbelt has no such indirection: TMPDIR points at the real host
    // path (`<container>/.scratch/<id>`), which is inside the subpath just
    // denied. Without this re-expose every macOS command would run with an
    // unusable TMPDIR, and anything using it (git, npm, cargo, mktemp) would
    // fail EPERM.
    //
    // Read from `scratch_tmp` rather than the temp dir the caller is using, so
    // this covers exactly the persistent scratch case. The ephemeral fallback
    // lives inside the workspace root and is already re-exposed by the
    // workspace rule above; matching it here too would be redundant, and a
    // looser test (such as "anything under the mask") would re-expose it by
    // accident. Only this workspace's directory is named, so other workspaces'
    // scratch stays denied.
    if let Some(scratch) = command.profile.scratch_tmp.as_deref() {
        if let Ok(scratch) = canonicalize_existing(scratch) {
            if scratch.starts_with(mask) {
                read.push(path_literal(&scratch)?);
                write.push(path_literal(&scratch)?);
            }
        }
    }
    for grant in &command.profile.filesystem.path_grants {
        let path = &grant.host_path;
        if !path.exists() {
            continue;
        }
        if !path.starts_with(mask) {
            continue;
        }
        read.push(path_literal(path)?);
        if grant.access == SandboxPathAccess::ReadWrite {
            write.push(path_literal(path)?);
        }
    }
    append_path_rule(profile, "allow file-read*", "subpath", &read);
    append_path_rule(profile, "allow file-write*", "subpath", &write);
    Ok(())
}

/// Deny private directories last, even when an earlier rule restored
/// writes to their parent (the workspace, memory or a member's craft).
fn append_hidden(profile: &mut String, command: &SandboxCommand) -> Result<(), String> {
    let filesystem = &command.profile.filesystem;
    let mut agents = Vec::new();
    let mut private = Vec::new();
    for path in &filesystem.hidden {
        if filesystem.is_private(path) {
            private.push(path_literal(path)?);
        } else {
            agents.push(path_literal(path)?);
        }
    }
    append_path_rule(profile, "deny file-read* file-write*", "subpath", &agents);
    if let Some(memory) = filesystem
        .memory
        .as_deref()
        .filter(|m| filesystem.is_agents_craft(m))
    {
        let memory = [path_literal(memory)?];
        append_path_rule(profile, "allow file-read*", "subpath", &memory);
        append_path_rule(profile, "allow file-write*", "subpath", &memory);
    }
    append_path_rule(profile, "deny file-read* file-write*", "subpath", &private);
    // Connecting to a Unix socket takes no file access.
    private.extend(agents);
    append_path_rule(profile, "deny network-outbound", "subpath", &private);
    Ok(())
}

/// CLAI's own state stays read-only inside the allowed roots (see
/// `EffectiveFilesystemPolicy::read_only_state`). The last matching rule wins,
/// so these rules follow the workspace grants and go by depth, as the Linux
/// mounts do: the state is denied, what is writable inside it (the workspace
/// in `~/.clai`, its scratch, the agent's memory, an ephemeral temp dir in
/// `.clai/tmp`) is allowed again, and state inside that is denied again.
fn append_read_only_state(
    profile: &mut String,
    command: &SandboxCommand,
    private_tmp: &Path,
) -> Result<(), String> {
    let filesystem = &command.profile.filesystem;
    let state = &filesystem.read_only_state;
    let tmp = canonicalize_existing(private_tmp).ok();
    let writable = std::iter::once(&filesystem.workspace_root)
        .chain(
            filesystem
                .path_grants
                .iter()
                .filter(|grant| grant.access == SandboxPathAccess::ReadWrite)
                .map(|grant| &grant.host_path),
        )
        .chain(&filesystem.pinned)
        .chain(&filesystem.memory)
        .chain(&tmp)
        .filter(|path| state.iter().any(|s| path != &s && path.starts_with(s)))
        .map(|path| (path, "allow"));
    let mut rules: Vec<_> = state
        .iter()
        .map(|path| (path, "deny"))
        .chain(writable)
        .collect();
    // At equal depth the deny comes last, so it wins.
    rules.sort_by_key(|(path, rule)| (path.components().count(), *rule));
    rules.dedup();
    for (path, rule) in rules {
        let rule = format!("{rule} file-write*");
        append_path_rule(profile, &rule, "subpath", &[path_literal(path)?]);
    }
    Ok(())
}

fn append_path_rule(profile: &mut String, rule: &str, filter: &str, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    profile.push('(');
    profile.push_str(rule);
    profile.push('\n');
    for path in paths {
        profile.push_str("  (");
        profile.push_str(filter);
        profile.push_str(" \"");
        profile.push_str(path);
        profile.push_str("\")\n");
    }
    profile.push_str(")\n");
}

/// Services the system resolver and TLS stack reach when network is on; the
/// set follows Chromium's `sandbox/policy/mac/network.sb`.
const HOST_NETWORK_MACH_SERVICES: [&str; 7] = [
    // mDNSResponder's XPC getaddrinfo, used by Network.framework clients.
    "com.apple.dnssd.service",
    // DNS resolver configuration (configd `dnsinfo`) and network settings.
    "com.apple.SystemConfiguration.DNSConfiguration",
    "com.apple.SystemConfiguration.configd",
    "com.apple.networkd",
    // Certificate trust evaluation for TLS.
    "com.apple.SecurityServer",
    "com.apple.ocspd",
    "com.apple.trustd.agent",
];

/// AF_SYSTEM/SYSPROTO_CONTROL sockets back the system resolver and network
/// framework; `network*` does not cover the `system-socket` operation.
const HOST_NETWORK_SYSTEM_SOCKET: &str =
    "(allow system-socket (require-all (socket-domain AF_SYSTEM) (socket-protocol 2)))";

fn append_mach_lookup_rule(profile: &mut String, network: &SandboxNetworkMode) {
    profile.push_str("(allow mach-lookup\n");
    profile.push_str("  (global-name \"com.apple.cfprefsd.agent\")\n");
    profile.push_str("  (global-name \"com.apple.cfprefsd.daemon\")\n");
    profile.push_str("  (global-name \"com.apple.system.logger\")\n");
    profile.push_str("  (global-name \"com.apple.system.opendirectoryd.libinfo\")\n");
    if matches!(network, SandboxNetworkMode::Host) {
        for service in HOST_NETWORK_MACH_SERVICES {
            profile.push_str("  (global-name \"");
            profile.push_str(service);
            profile.push_str("\")\n");
        }
    }
    profile.push_str(")\n");
}

fn add_default_filters(
    read_filters: &mut BTreeSet<PathFilter>,
    write_filters: &mut BTreeSet<PathFilter>,
    metadata_filters: &mut BTreeSet<PathFilter>,
) -> Result<(), String> {
    for path in [
        "/System",
        "/Library",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/private/etc",
        "/private/var/db",
        "/Applications/Xcode.app",
        "/Library/Developer",
        "/opt/homebrew",
        "/nix/store",
        "/run/current-system",
    ] {
        add_existing_dir_filter(read_filters, metadata_filters, Path::new(path))?;
    }

    for path in ["/dev/null", "/dev/random", "/dev/urandom", "/dev/zero"] {
        add_literal_filter(read_filters, metadata_filters, Path::new(path))?;
        if path == "/dev/null" {
            add_literal_filter(write_filters, metadata_filters, Path::new(path))?;
        }
    }

    // `/bin/sh` is a trampoline: it readlinks `/private/var/select/sh` to pick
    // bash, dash or zsh, and warns on stderr for every command when denied.
    add_literal_filter(
        read_filters,
        metadata_filters,
        Path::new("/private/var/select/sh"),
    )?;

    Ok(())
}

fn add_grant_filters(
    read_filters: &mut BTreeSet<PathFilter>,
    write_filters: &mut BTreeSet<PathFilter>,
    metadata_filters: &mut BTreeSet<PathFilter>,
    grant: &SandboxPathGrant,
) -> Result<(), String> {
    // Tolerate a grant vanishing between the prune in `run` and profile
    // construction (or a caller that skipped the prune): skipping the filter
    // only removes access, matching the lenient `*-bind-try` semantics of the
    // Linux backend, whereas erroring would abort the whole command.
    let path = &grant.host_path;
    if !path.exists() {
        return Ok(());
    }
    if path.is_dir() {
        add_dir_filter(read_filters, metadata_filters, path)?;
        if grant.access == SandboxPathAccess::ReadWrite {
            add_dir_filter(write_filters, metadata_filters, path)?;
        }
    } else {
        add_literal_filter(read_filters, metadata_filters, path)?;
        if grant.access == SandboxPathAccess::ReadWrite {
            add_literal_filter(write_filters, metadata_filters, path)?;
        }
    }
    Ok(())
}

fn add_existing_dir_filter(
    filters: &mut BTreeSet<PathFilter>,
    metadata_filters: &mut BTreeSet<PathFilter>,
    path: &Path,
) -> Result<(), String> {
    if path.is_dir() {
        add_dir_filter(filters, metadata_filters, path)?;
    }
    Ok(())
}

fn add_dir_filter(
    filters: &mut BTreeSet<PathFilter>,
    metadata_filters: &mut BTreeSet<PathFilter>,
    path: &Path,
) -> Result<(), String> {
    add_ancestor_metadata_filters(metadata_filters, path)?;
    filters.insert(PathFilter::Literal(path_literal(path)?));
    filters.insert(PathFilter::Subpath(path_literal(path)?));
    Ok(())
}

fn add_literal_filter(
    filters: &mut BTreeSet<PathFilter>,
    metadata_filters: &mut BTreeSet<PathFilter>,
    path: &Path,
) -> Result<(), String> {
    add_ancestor_metadata_filters(metadata_filters, path)?;
    filters.insert(PathFilter::Literal(path_literal(path)?));
    Ok(())
}

fn add_ancestor_metadata_filters(
    filters: &mut BTreeSet<PathFilter>,
    path: &Path,
) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => current.push(Path::new("/")),
            Component::Normal(part) => {
                filters.insert(PathFilter::Literal(path_literal(&current)?));
                current.push(part);
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {}
        }
    }
    if let Some(parent) = path.parent() {
        filters.insert(PathFilter::Literal(path_literal(parent)?));
    }
    Ok(())
}

fn canonicalize_existing(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path)
        .map_err(|error| format!("Failed to canonicalize {}: {}", path.display(), error))
}

fn append_rule(profile: &mut String, operation: &str, filters: &BTreeSet<PathFilter>) {
    if filters.is_empty() {
        return;
    }

    profile.push_str("(allow ");
    profile.push_str(operation);
    profile.push('\n');
    for filter in filters {
        match filter {
            PathFilter::Literal(path) => {
                profile.push_str("  (literal \"");
                profile.push_str(path);
                profile.push_str("\")\n");
            }
            PathFilter::Subpath(path) => {
                profile.push_str("  (subpath \"");
                profile.push_str(path);
                profile.push_str("\")\n");
            }
        }
    }
    profile.push_str(")\n");
}

fn path_literal(path: &Path) -> Result<String, String> {
    os_str_literal(path.as_os_str())
}

fn os_str_literal(value: &OsStr) -> Result<String, String> {
    let text = std::str::from_utf8(value.as_bytes())
        .map_err(|_| "Sandbox paths must be valid UTF-8 on macOS".to_string())?;
    Ok(escape_sbpl_string(text))
}

fn escape_sbpl_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn looks_like_sandbox_exec_setup_failure(output: &SandboxCommandOutput) -> bool {
    if output.success {
        return false;
    }
    if !output.stdout.is_empty() {
        return false;
    }
    output
        .stderr
        .lines()
        .any(|line| line.trim_start().starts_with("sandbox-exec:"))
}

fn classify_sandbox_exec_failure(stderr: &str) -> String {
    let detail = stderr.trim();
    if detail.is_empty() {
        "Sandboxed shell failed to start: sandbox-exec exited before running the command"
            .to_string()
    } else {
        format!("Sandboxed shell failed to start: {}", detail)
    }
}

#[cfg(test)]
fn os(value: impl AsRef<OsStr>) -> std::ffi::OsString {
    value.as_ref().to_os_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::sandbox::{
        SandboxEnv, SandboxPathGrant, SandboxProfile, SandboxSessionBusMode,
    };

    const RESOLV_CONF_READ: &str = "(literal \"/private/var/run/resolv.conf\")";
    const VAR_SYMLINK_METADATA: &str = "(literal \"/var\")";
    const SH_SELECT_LINK: &str = "(literal \"/private/var/select/sh\")";

    /// A path that is guaranteed absent: a tempdir created and immediately
    /// dropped (deleted). Safer than hardcoding a literal that could one day
    /// exist and silently un-pin the regression.
    fn vanished_path() -> PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale-grant");
        drop(dir);
        assert!(!path.exists());
        path
    }

    fn sample_command(workspace: &Path) -> SandboxCommand {
        SandboxCommand {
            argv: vec![os("/bin/sh"), os("-lc"), os("pwd")],
            cwd: workspace.to_path_buf(),
            timeout_ms: 1_000,
            max_output_chars: 1_000,
            profile: SandboxProfile::for_test(
                workspace.to_path_buf(),
                vec![],
                SandboxNetworkMode::Host,
                SandboxSessionBusMode::Deny,
                SandboxEnv::filtered_from_iter(
                    [("PATH", "/usr/bin:/bin")],
                    workspace,
                    SandboxSessionBusMode::Deny,
                ),
                None,
            ),
        }
    }

    #[test]
    fn profile_allows_workspace_read_write_and_network_when_enabled() {
        let workspace = tempfile::tempdir().unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
        let command = sample_command(workspace.path());

        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();
        let workspace_path = escape_sbpl_string(&workspace.path().display().to_string());

        assert!(profile.contains("(deny default)"));
        // macOS 26 /bin/sh reads `/` at startup and aborts without this.
        assert!(profile.contains("(allow file-read-data (literal \"/\"))"));
        assert!(!profile.contains("(subpath \"/\")"));
        assert!(profile.contains("(allow network*)"));
        assert!(profile.contains(HOST_NETWORK_SYSTEM_SOCKET));
        assert!(profile.contains(RESOLV_CONF_READ));
        assert!(profile.contains(VAR_SYMLINK_METADATA));
        for service in HOST_NETWORK_MACH_SERVICES {
            assert!(profile.contains(&format!("(global-name \"{service}\")")));
        }
        assert!(profile.contains(&format!("(subpath \"{}\")", workspace_path)));
        assert!(
            profile.contains("(allow file-write*"),
            "workspace should be writable; profile: {profile}"
        );
    }

    #[test]
    fn profile_masks_sibling_workspaces_but_reexposes_own() {
        // A broad $HOME grant would expose sibling workspaces under
        // ~/.clai/workspaces. The container is denied, then the agent's own
        // workspace is re-allowed AFTER the deny (seatbelt is last-match-wins).
        let home = tempfile::tempdir().unwrap();
        let container = home.path().join(".clai").join("workspaces");
        let workspace = container.join("ws-abc");
        std::fs::create_dir_all(&workspace).unwrap();
        let private_tmp = tempfile::tempdir_in(&workspace).unwrap();

        let mut command = sample_command(&workspace);
        command.profile.filesystem.workspace_root = workspace.clone();
        command.cwd = workspace.clone();
        command.profile.env = SandboxEnv::filtered_from_iter(
            [("PATH", "/usr/bin:/bin")],
            home.path(),
            SandboxSessionBusMode::Deny,
        );
        command.profile.filesystem.path_grants = vec![SandboxPathGrant {
            host_path: home.path().to_path_buf(),
            access: SandboxPathAccess::ReadOnly,
        }];

        command.profile.filesystem = super::super::filesystem::EffectiveFilesystemPolicy::compile(
            &command.profile.filesystem.workspace_root,
            &command.profile.filesystem.path_grants,
            command.profile.env.home().map(Path::new),
        )
        .unwrap();
        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

        let container_c =
            escape_sbpl_string(&fs::canonicalize(&container).unwrap().display().to_string());
        let workspace_c =
            escape_sbpl_string(&fs::canonicalize(&workspace).unwrap().display().to_string());

        let deny = format!(
            "(deny file-read* file-write*\n  (subpath \"{}\")",
            container_c
        );
        let deny_idx = profile
            .find(&deny)
            .unwrap_or_else(|| panic!("container should be denied; profile:\n{profile}"));
        // The own-workspace allow must appear AFTER the deny to win.
        let reexpose_idx = profile
            .rfind(&format!("(subpath \"{}\")", workspace_c))
            .unwrap_or_else(|| panic!("workspace should be re-exposed; profile:\n{profile}"));
        assert!(
            reexpose_idx > deny_idx,
            "workspace re-expose must come after the deny; profile:\n{profile}"
        );
    }

    #[test]
    fn profile_hides_agents_crafts_but_reexposes_the_members_own() {
        // A $HOME grant exposes every agent's craft under ~/.clai/agents. The
        // directory is denied after the grant's allows, then the member's own
        // craft allowed again after the deny (seatbelt is last-match-wins).
        // The same without any grant.
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let app = home.join(".clai");
        let workspace = app.join("workspaces").join("ws");
        let agents = app.join("agents");
        let own = agents.join("me").join("craft");
        fs::create_dir_all(workspace.join(".clai").join("tmp")).unwrap();
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(agents.join("other").join("craft")).unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.join(".clai").join("tmp")).unwrap();

        let home_grant = [SandboxPathGrant {
            host_path: home.clone(),
            access: SandboxPathAccess::ReadWrite,
        }];
        for grants in [&home_grant[..], &[]] {
            let mut command = sample_command(&workspace);
            command.profile.filesystem =
                super::super::filesystem::EffectiveFilesystemPolicy::compile_with(
                    &workspace,
                    grants,
                    Some(&home),
                    Some(&app),
                    Some(&own),
                )
                .unwrap();
            let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();
            let literal = |path: &Path| escape_sbpl_string(&path.display().to_string());

            let deny = format!(
                "(deny file-read* file-write*\n  (subpath \"{}\")\n)",
                literal(&agents)
            );
            let denied = profile
                .find(&deny)
                .unwrap_or_else(|| panic!("agents should be denied; profile:\n{profile}"));
            for operation in ["file-read*", "file-write*"] {
                let grant_allow = profile
                    .find(&format!("(allow {operation}\n"))
                    .unwrap_or_else(|| {
                        panic!("{operation} should be allowed; profile:\n{profile}")
                    });
                assert!(grant_allow < denied, "{operation}; profile:\n{profile}");
                let reexposed = profile
                    .rfind(&format!(
                        "(allow {operation}\n  (subpath \"{}\")\n)",
                        literal(&own)
                    ))
                    .unwrap_or_else(|| {
                        panic!("own craft should be {operation}; profile:\n{profile}")
                    });
                assert!(reexposed > denied, "{operation}; profile:\n{profile}");
            }
            // After the deny, nothing among the agents' craft folders but the
            // member's own is allowed again.
            for (at, _) in profile[denied..].match_indices("(allow ") {
                let rule = &profile[denied + at..];
                let rule = &rule[..rule.find("\n)").unwrap()];
                for quoted in rule.split('"').skip(1).step_by(2) {
                    let path = Path::new(quoted);
                    assert!(
                        !path.starts_with(&agents) || path == own,
                        "{quoted}; profile:\n{profile}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_private_child_is_denied_after_the_memory_or_craft_allow() {
        use super::super::filesystem::EffectiveFilesystemPolicy;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let app = home.join(".clai");
        let workspace = app.join("workspaces/ws");
        let main = workspace.join(".clai/memory");
        let own = app.join("agents/me/craft");
        for (memory, craft) in [(&main, None), (&own, Some(own.as_path()))] {
            let group = memory.join("group");
            let private = group.join("private");
            fs::create_dir_all(&private).unwrap();
            let link = app.join("run");
            std::os::unix::fs::symlink(&private, &link).unwrap();
            let mut command = sample_command(&workspace);
            command.profile.filesystem = EffectiveFilesystemPolicy::compile_with(
                &workspace,
                &[],
                Some(&home),
                Some(&app),
                craft,
            )
            .unwrap();
            let profile = seatbelt_profile(&command, &home).unwrap();
            let allow = format!(
                "(allow file-write*\n  (subpath \"{}\")",
                path_literal(memory).unwrap()
            );
            let (_, after) = profile
                .rsplit_once(&allow)
                .unwrap_or_else(|| panic!("{profile}"));
            let (_, pinned) = after
                .split_once("(deny file-write-unlink\n")
                .unwrap_or_else(|| panic!("{profile}"));
            assert!(
                pinned.contains(&format!("(literal \"{}\")", path_literal(&group).unwrap())),
                "{profile}"
            );
            let filter = format!("(subpath \"{}\")", path_literal(&private).unwrap());
            for rule in ["(deny file-read* file-write*", "(deny network-outbound"] {
                let (_, after) = after
                    .split_once(rule)
                    .unwrap_or_else(|| panic!("{profile}"));
                assert!(
                    after.split("\n)").next().unwrap().contains(&filter),
                    "{profile}"
                );
            }
            fs::remove_file(link).unwrap();
        }
    }

    /// A private directory is denied after every allow that covers it,
    /// whatever the grants, and nothing inside it is allowed again.
    #[test]
    fn profile_hides_the_private_directories() {
        for name in ["credentials", "run"] {
            profile_hides(name);
        }
    }

    fn profile_hides(name: &str) {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let app = home.join(".clai");
        let workspace = app.join("workspaces").join("ws");
        let private = app.join(name);
        fs::create_dir_all(workspace.join(".clai").join("tmp")).unwrap();
        fs::create_dir_all(&private).unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.join(".clai").join("tmp")).unwrap();
        let literal = |path: &Path| escape_sbpl_string(&path.display().to_string());
        let grant = |path: &Path, access| SandboxPathGrant {
            host_path: path.to_path_buf(),
            access,
        };
        for grants in [
            vec![],
            vec![grant(&home, SandboxPathAccess::ReadOnly)],
            vec![grant(&home, SandboxPathAccess::ReadWrite)],
            vec![grant(&app, SandboxPathAccess::ReadWrite)],
            vec![
                grant(&home, SandboxPathAccess::ReadOnly),
                grant(&private, SandboxPathAccess::ReadWrite),
            ],
        ] {
            let mut command = sample_command(&workspace);
            command.profile.filesystem =
                super::super::filesystem::EffectiveFilesystemPolicy::compile_in(
                    &workspace,
                    &grants,
                    Some(&home),
                    Some(&app),
                )
                .unwrap();
            let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();
            let deny = format!(
                "(deny file-read* file-write*\n  (subpath \"{}\")\n)",
                literal(&private)
            );
            let denied = profile
                .find(&deny)
                .unwrap_or_else(|| panic!("{name} should be denied; profile:\n{profile}"));
            let grant_allow = profile
                .find("(allow file-read*\n")
                .unwrap_or_else(|| panic!("the grant should be allowed; profile:\n{profile}"));
            assert!(grant_allow < denied, "{grants:?}; profile:\n{profile}");
            let connect = format!(
                "(deny network-outbound\n  (subpath \"{}\")\n)",
                literal(&private)
            );
            let (_, after) = profile.split_once("(allow network*)").unwrap();
            assert!(after.contains(&connect), "{grants:?}; profile:\n{profile}");
            for (at, _) in profile[denied..].match_indices("(allow ") {
                let rule = &profile[denied + at..];
                let rule = &rule[..rule.find("\n)").unwrap()];
                for quoted in rule.split('"').skip(1).step_by(2) {
                    let path = Path::new(quoted);
                    assert!(
                        !path.starts_with(&private) && !private.starts_with(path),
                        "{quoted}; profile:\n{profile}"
                    );
                }
            }
        }
    }

    /// A command of a workspace in `home`'s app directory, which has the
    /// directory of the core's socket.
    #[cfg(target_os = "macos")]
    fn command_in_app(home: &Path, grants: &[SandboxPathGrant]) -> SandboxCommand {
        let app = home.join(".clai");
        let workspace = app.join("workspaces").join("ws");
        fs::create_dir_all(workspace.join(".clai").join("tmp")).unwrap();
        fs::create_dir_all(app.join("run")).unwrap();
        let mut command = sample_command(&workspace);
        command.profile.filesystem =
            super::super::filesystem::EffectiveFilesystemPolicy::compile_in(
                &workspace,
                grants,
                Some(home),
                Some(&app),
            )
            .unwrap();
        command
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn private_directories_are_hidden_under_their_stored_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let app = home.join(".clai");
        fs::create_dir(&app).unwrap();
        let private_dirs = [("run", "Run"), ("credentials", "Credentials")];
        for (lower, stored) in private_dirs {
            let stored_path = app.join(stored);
            fs::create_dir(&stored_path).unwrap();
            let unsupported = match fs::canonicalize(app.join(lower)) {
                Ok(path) if path == stored_path => None,
                Ok(path) => Some(format!("realpath returned {}, expected stored name {}", path.display(), stored_path.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Some(format!("test volume is case-sensitive: lowercase alias {lower} is missing for {stored}"))
                }
                Err(error) => panic!("could not resolve private directory: {error}"),
            };
            if let Some(reason) = unsupported {
                assert!(
                    std::env::var_os("CLAI_REQUIRE_MACOS_STORED_NAMES").is_none(),
                    "CLAI_REQUIRE_MACOS_STORED_NAMES is set, but this test cannot run: {reason}"
                );
                eprintln!("skipped: {reason}");
                return;
            }
            fs::write(stored_path.join("marker"), "private").unwrap();
        }
        let grant = |host_path| SandboxPathGrant {
            host_path,
            access: SandboxPathAccess::ReadOnly,
        };
        let control = app.join("note");
        fs::write(&control, "neighbor").unwrap();
        for (grants, expected_grants, readable) in [
            (vec![], 0, Path::new("note")),
            (
                vec![grant(app.join("Run")), grant(app.join("credentials"))],
                0,
                Path::new("note"),
            ),
            (vec![grant(app.clone())], 1, control.as_path()),
        ] {
            let mut command = command_in_app(&home, &grants);
            let policy = &command.profile.filesystem;
            for (lower, stored) in private_dirs {
                assert!(policy.hidden.contains(&app.join(stored)), "{policy:?}");
                for spelling in [lower, stored] {
                    let path = app.join(spelling).join("marker");
                    assert!(policy.authorize_read(path.to_str().unwrap()).is_err());
                }
            }
            assert_eq!(policy.path_grants.len(), expected_grants, "{policy:?}");
            fs::write(command.cwd.join("note"), "neighbor").unwrap();
            command.argv = vec![
                os("/bin/sh"),
                os("-c"),
                os("/bin/cat \"$1\" || exit 1; shift
                    for marker do
                        if /bin/cat \"$marker\"; then exit 2; fi
                    done"),
                os("sh"),
                os(readable),
            ];
            for (lower, stored) in private_dirs {
                for spelling in [lower, stored] {
                    command.argv.push(os(app.join(spelling).join("marker")));
                }
            }
            command.profile.network = SandboxNetworkMode::Disabled;
            command.timeout_ms = 10_000;
            let output = run(command).await.unwrap();
            assert!(output.success, "{grants:?}: {output:?}");
            assert_eq!(output.stdout, "neighbor", "{grants:?}: {output:?}");
        }
    }

    /// With the real `sandbox-exec`. The control socket differs only in its
    /// directory, so a refusal there would be for another reason. With the
    /// network off no socket is reached.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_command_cannot_connect_to_a_socket_in_a_private_directory() {
        use std::io::Write;
        use std::os::unix::{fs::symlink, net::UnixListener};
        use SandboxNetworkMode::{Disabled, Host};

        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        command_in_app(&home, &[]);
        let listen = |socket: PathBuf| {
            let listener = UnixListener::bind(&socket).unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let _ = stream.unwrap().write_all(b"reached");
                }
            });
            socket
        };
        let private = listen(home.join(".clai/run/core.sock"));
        let control = listen(home.join(".clai/control.sock"));
        let private_link = home.join("private.sock");
        symlink(&private, &private_link).unwrap();
        let control_link = home.join("link.sock");
        symlink(&control, &control_link).unwrap();
        let none: &[SandboxPathGrant] = &[];
        let granted: &[SandboxPathGrant] = &[SandboxPathGrant {
            host_path: home.clone(),
            access: SandboxPathAccess::ReadOnly,
        }];

        for (network, grants, socket, reached) in [
            (Host, none, &control, true),
            (Host, none, &private, false),
            (Host, granted, &control, true),
            (Host, granted, &private, false),
            (Host, granted, &control_link, true),
            (Host, granted, &private_link, false),
            (Disabled, granted, &control, false),
            (Disabled, granted, &private, false),
        ] {
            let mut command = command_in_app(&home, grants);
            command.argv = vec![os("/usr/bin/nc"), os("-U"), os(socket)];
            command.timeout_ms = 30_000;
            command.profile.network = network.clone();
            let output = run(command).await.unwrap();
            let case = format!("{network:?} {grants:?} {socket:?}: {output:?}");
            assert_eq!(output.stdout.contains("reached"), reached, "{case}");
        }
    }

    #[test]
    fn profile_denies_writes_to_clai_state_by_depth_and_pins_its_directories() {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let app = home.join(".clai");
        let workspace = app.join("workspaces").join("ws");
        let state = workspace.join(".clai");
        fs::create_dir_all(state.join("memory")).unwrap();
        fs::create_dir_all(state.join("tmp")).unwrap();
        // The ephemeral temp fallback lives in `.clai/tmp`.
        let private_tmp = tempfile::tempdir_in(state.join("tmp")).unwrap();

        let mut command = sample_command(&workspace);
        command.profile.filesystem =
            super::super::filesystem::EffectiveFilesystemPolicy::compile_in(
                &workspace,
                &[SandboxPathGrant {
                    host_path: home.clone(),
                    access: SandboxPathAccess::ReadWrite,
                }],
                Some(&home),
                Some(&app),
            )
            .unwrap();
        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

        let rule = |rule: &str, filter: &str, path: &Path| {
            let rule = format!(
                "({rule} file-write*\n  ({filter} \"{}\")\n)",
                escape_sbpl_string(&path.display().to_string())
            );
            profile
                .rfind(&rule)
                .unwrap_or_else(|| panic!("expected {rule}; profile:\n{profile}"))
        };
        let app_denied = rule("deny", "subpath", &app);
        assert!(rule("deny", "subpath", &state) > rule("allow", "subpath", &workspace));
        assert!(rule("allow", "subpath", &workspace) > app_denied);
        let state_denied = rule("deny", "subpath", &state);
        assert!(rule("allow", "subpath", &state.join("memory")) > state_denied);
        assert!(rule("allow", "subpath", private_tmp.path()) > state_denied);
        // From the first state deny on, only paths inside the app directory
        // are allowed again, and never the workspace state itself.
        assert_eq!(profile.find("(deny file-write*\n"), Some(app_denied));
        let opener = "(allow file-write*\n  (subpath \"";
        for (at, _) in profile[app_denied..].match_indices(opener) {
            let rest = &profile[app_denied + at + opener.len()..];
            let path = &rest[..rest.find('"').unwrap()];
            assert!(
                Path::new(path).starts_with(&app),
                "{path}; profile:\n{profile}"
            );
        }
        assert!(!profile[state_denied..].contains(&format!(
            "(allow file-write*\n  (subpath \"{}\")",
            escape_sbpl_string(&state.display().to_string())
        )));
        // The roots that hold the state cannot be renamed, last of all.
        let pinned = profile
            .rfind("(deny file-write-unlink\n  (literal ")
            .unwrap_or_else(|| panic!("pinned directories should be denied; profile:\n{profile}"));
        assert!(pinned > state_denied);
        for path in [&home, &workspace] {
            assert!(profile[pinned..].contains(&format!(
                "(literal \"{}\")",
                escape_sbpl_string(&path.display().to_string())
            )));
        }

        // A write grant on the workspace directory as well: inside the app
        // directory it is allowed, then denied at the same depth, so no
        // workspace can be planted in it. Another workspace in it is allowed
        // again, and its `.clai` denied again.
        let container = app.join("workspaces");
        let sibling = container.join("other");
        fs::create_dir_all(sibling.join(".clai")).unwrap();
        command.profile.filesystem =
            super::super::filesystem::EffectiveFilesystemPolicy::compile_in(
                &workspace,
                &[home.clone(), container.clone()].map(|host_path| SandboxPathGrant {
                    host_path,
                    access: SandboxPathAccess::ReadWrite,
                }),
                Some(&home),
                Some(&app),
            )
            .unwrap();
        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();
        let rule = |rule: &str, path: &Path| {
            profile
                .rfind(&format!(
                    "({rule} file-write*\n  (subpath \"{}\")\n)",
                    escape_sbpl_string(&path.display().to_string())
                ))
                .unwrap_or_else(|| panic!("expected {rule} on {path:?}; profile:\n{profile}"))
        };
        assert!(rule("allow", &container) < rule("deny", &container));
        assert!(rule("deny", &container) < rule("allow", &sibling));
        assert!(rule("allow", &sibling) < rule("deny", &sibling.join(".clai")));
    }

    #[test]
    fn profile_omits_network_when_disabled() {
        let workspace = tempfile::tempdir().unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
        let mut command = sample_command(workspace.path());
        command.profile.network = SandboxNetworkMode::Disabled;

        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

        assert!(!profile.contains("(allow network*)"));
        assert!(!profile.contains("system-socket"));
        assert!(!profile.contains("resolv.conf"));
        assert!(!profile.contains(VAR_SYMLINK_METADATA));
        for service in HOST_NETWORK_MACH_SERVICES {
            assert!(!profile.contains(service), "{service} leaked: {profile}");
        }
    }

    // macOS /bin/sh readlinks `/private/var/select/sh` before exec'ing the
    // real shell; the grant is a shell concern, so it holds in every network
    // mode.
    #[test]
    fn profile_lets_sh_trampoline_read_select_link_in_every_network_mode() {
        for network in [SandboxNetworkMode::Disabled, SandboxNetworkMode::Host] {
            let workspace = tempfile::tempdir().unwrap();
            let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
            let mut command = sample_command(workspace.path());
            command.profile.network = network.clone();

            let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

            let read_section = profile
                .split("(allow file-read*\n")
                .nth(1)
                .expect("read section should exist");
            assert!(
                read_section.contains(SH_SELECT_LINK),
                "{network:?}: select link must be readable; profile:\n{profile}"
            );
            let metadata_section = profile
                .split("(allow file-read-metadata\n")
                .nth(1)
                .expect("metadata section should exist");
            assert!(
                metadata_section.contains("(literal \"/private/var/select\")"),
                "{network:?}: select dir metadata missing; profile:\n{profile}"
            );
            assert!(
                !profile.contains("(subpath \"/private/var\")"),
                "{network:?}: /private/var must not be opened wholesale; profile:\n{profile}"
            );
        }
    }

    #[test]
    fn profile_maps_read_only_and_read_write_grants() {
        let workspace = tempfile::tempdir().unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
        let read_only = tempfile::tempdir().unwrap();
        let read_write = tempfile::tempdir().unwrap();
        let mut command = sample_command(workspace.path());
        command.profile.filesystem = super::super::filesystem::EffectiveFilesystemPolicy::compile(
            workspace.path(),
            &[
                SandboxPathGrant {
                    host_path: read_only.path().to_path_buf(),
                    access: SandboxPathAccess::ReadOnly,
                },
                SandboxPathGrant {
                    host_path: read_write.path().to_path_buf(),
                    access: SandboxPathAccess::ReadWrite,
                },
            ],
            None,
        )
        .unwrap();

        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();
        let ro_path = escape_sbpl_string(
            &fs::canonicalize(read_only.path())
                .unwrap()
                .display()
                .to_string(),
        );
        let rw_path = escape_sbpl_string(
            &fs::canonicalize(read_write.path())
                .unwrap()
                .display()
                .to_string(),
        );

        assert!(profile.contains(&format!("(subpath \"{}\")", ro_path)));
        assert!(profile.contains(&format!("(subpath \"{}\")", rw_path)));

        let write_section = profile
            .split("(allow file-write*")
            .nth(1)
            .expect("write section should exist");
        assert!(!write_section.contains(&format!("(subpath \"{}\")", ro_path)));
        assert!(write_section.contains(&format!("(subpath \"{}\")", rw_path)));
    }

    // Regression for "a deleted filesystem-grant path breaks bash_exec
    // entirely": a stale grant is pruned (live ones kept) instead of failing
    // the whole command up front.
    #[test]
    fn prune_missing_grants_drops_stale_grant_and_keeps_live_ones() {
        let workspace = tempfile::tempdir().unwrap();
        let live = tempfile::tempdir().unwrap();
        let live_grant = SandboxPathGrant {
            host_path: live.path().to_path_buf(),
            access: SandboxPathAccess::ReadWrite,
        };
        let mut command = sample_command(workspace.path());
        command.profile.filesystem.path_grants = vec![
            SandboxPathGrant {
                host_path: vanished_path(),
                access: SandboxPathAccess::ReadOnly,
            },
            live_grant.clone(),
        ];

        prune_missing_grants(&mut command);

        assert_eq!(
            command.profile.filesystem.path_grants,
            vec![live_grant],
            "stale grant should be pruned, live grant kept"
        );
    }

    // Even if a stale grant survives to profile construction (TOCTOU between
    // the prune and the build), the profile builds without it instead of
    // erroring the whole command.
    #[test]
    fn profile_builds_despite_missing_grant_path() {
        let workspace = tempfile::tempdir().unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
        let mut command = sample_command(workspace.path());
        command.profile.filesystem.path_grants = vec![SandboxPathGrant {
            host_path: vanished_path(),
            access: SandboxPathAccess::ReadOnly,
        }];

        let profile = seatbelt_profile(&command, private_tmp.path())
            .expect("profile should build despite the stale grant");
        assert!(
            !profile.contains("stale-grant"),
            "stale grant path must not appear in the profile:\n{profile}"
        );
    }

    #[test]
    fn profile_escapes_path_literals() {
        assert_eq!(
            escape_sbpl_string("/tmp/a \"quoted\" path\\name"),
            "/tmp/a \\\"quoted\\\" path\\\\name"
        );
    }

    #[test]
    fn profile_does_not_allow_all_mach_lookups() {
        let workspace = tempfile::tempdir().unwrap();
        let private_tmp = tempfile::tempdir_in(workspace.path()).unwrap();
        let command = sample_command(workspace.path());

        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

        assert!(!profile.contains("(allow mach-lookup)\n"));
        assert!(profile.contains("(global-name \"com.apple.system.logger\")"));
        assert!(profile.contains("(global-name \"com.apple.dnssd.service\")"));
    }

    #[test]
    fn setup_failure_requires_sandbox_exec_stderr_prefix() {
        let output = SandboxCommandOutput {
            cwd: PathBuf::from("/tmp"),
            exit_code: Some(1),
            success: false,
            stdout: String::new(),
            stderr: "sandbox-exec: profile compilation failed\n".to_string(),
        };

        assert!(looks_like_sandbox_exec_setup_failure(&output));

        let inner_command_output = SandboxCommandOutput {
            stderr: "sandbox-exec: printed by the child\n".to_string(),
            stdout: "child ran\n".to_string(),
            ..output
        };
        assert!(!looks_like_sandbox_exec_setup_failure(
            &inner_command_output
        ));
    }

    /// Regression for the blocker this backend hit when scratch moved into the
    /// workspace container: on macOS the scratch dir is handed over BY HOST
    /// PATH (TMPDIR), not through a mount as on Linux, so the container deny
    /// that hides other workspaces' scratch also covered the owner's own. Every
    /// command then ran with an unusable TMPDIR. The own scratch dir must be
    /// re-exposed AFTER the deny (seatbelt is last-match-wins).
    #[test]
    fn profile_reexposes_own_scratch_after_the_container_deny() {
        let home = tempfile::tempdir().unwrap();
        let container = home.path().join(".clai").join("workspaces");
        let workspace = container.join("ws-abc");
        std::fs::create_dir_all(&workspace).unwrap();

        let scratch = container.join(".scratch");
        let mine = scratch.join("mine-0000000000000000");
        let theirs = scratch.join("theirs-1111111111111111");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();

        let mut command = sample_command(&workspace);
        command.profile.filesystem.workspace_root = workspace.clone();
        command.cwd = workspace;
        command.profile.scratch_tmp = Some(mine.clone());
        command.profile.env = SandboxEnv::filtered_from_iter(
            [("PATH", "/usr/bin:/bin")],
            home.path(),
            SandboxSessionBusMode::Deny,
        );
        command.profile.filesystem.path_grants = vec![SandboxPathGrant {
            host_path: home.path().to_path_buf(),
            access: SandboxPathAccess::ReadOnly,
        }];

        command.profile.filesystem = super::super::filesystem::EffectiveFilesystemPolicy::compile(
            &command.profile.filesystem.workspace_root,
            &command.profile.filesystem.path_grants,
            command.profile.env.home().map(Path::new),
        )
        .unwrap();
        let profile = seatbelt_profile(&command, &mine).unwrap();

        let container_c =
            escape_sbpl_string(&fs::canonicalize(&container).unwrap().display().to_string());
        let mine_c = escape_sbpl_string(&fs::canonicalize(&mine).unwrap().display().to_string());
        let theirs_c =
            escape_sbpl_string(&fs::canonicalize(&theirs).unwrap().display().to_string());

        let deny_idx = profile
            .find(&format!(
                "(deny file-read* file-write*\n  (subpath \"{}\")",
                container_c
            ))
            .unwrap_or_else(|| panic!("container should be denied; profile:\n{profile}"));

        // The owner's scratch must win, i.e. appear after the deny.
        let own_idx = profile
            .rfind(&format!("(subpath \"{}\")", mine_c))
            .unwrap_or_else(|| panic!("own scratch should be re-exposed; profile:\n{profile}"));
        assert!(
            own_idx > deny_idx,
            "own scratch must be re-exposed after the deny; profile:\n{profile}"
        );

        // ...but only the owner's. Another workspace's scratch stays denied.
        assert!(
            !profile.contains(&format!("(subpath \"{}\")", theirs_c)),
            "another workspace's scratch must not be re-exposed; profile:\n{profile}"
        );
    }

    /// The ephemeral fallback lives inside the workspace root, so when a
    /// container mask IS present it must not be re-exposed a second time by the
    /// scratch branch — the `starts_with(mask)` guard is what keeps that branch
    /// specific to real scratch dirs.
    #[test]
    fn profile_does_not_add_a_scratch_reexpose_for_the_ephemeral_fallback() {
        let home = tempfile::tempdir().unwrap();
        let container = home.path().join(".clai").join("workspaces");
        let workspace = container.join("ws-abc");
        std::fs::create_dir_all(&workspace).unwrap();
        // Ephemeral fallback: inside the workspace, NOT under `.scratch`.
        let private_tmp = tempfile::tempdir_in(&workspace).unwrap();

        let mut command = sample_command(&workspace);
        command.profile.filesystem.workspace_root = workspace.clone();
        command.cwd = workspace.clone();
        command.profile.scratch_tmp = None;
        command.profile.env = SandboxEnv::filtered_from_iter(
            [("PATH", "/usr/bin:/bin")],
            home.path(),
            SandboxSessionBusMode::Deny,
        );
        command.profile.filesystem.path_grants = vec![SandboxPathGrant {
            host_path: home.path().to_path_buf(),
            access: SandboxPathAccess::ReadOnly,
        }];

        command.profile.filesystem = super::super::filesystem::EffectiveFilesystemPolicy::compile(
            &command.profile.filesystem.workspace_root,
            &command.profile.filesystem.path_grants,
            command.profile.env.home().map(Path::new),
        )
        .unwrap();
        let profile = seatbelt_profile(&command, private_tmp.path()).unwrap();

        let container_c =
            escape_sbpl_string(&fs::canonicalize(&container).unwrap().display().to_string());
        let tmp_c = escape_sbpl_string(
            &fs::canonicalize(private_tmp.path())
                .unwrap()
                .display()
                .to_string(),
        );
        let workspace_c =
            escape_sbpl_string(&fs::canonicalize(&workspace).unwrap().display().to_string());

        // The mask really is in play here (otherwise this asserts nothing).
        let deny_idx = profile
            .find(&format!(
                "(deny file-read* file-write*\n  (subpath \"{}\")",
                container_c
            ))
            .unwrap_or_else(|| panic!("container should be denied; profile:\n{profile}"));

        // The ephemeral dir gets no re-expose of its own — it is covered by the
        // workspace re-expose, which must itself come after the deny.
        assert!(
            !profile[deny_idx..].contains(&format!("(subpath \"{}\")", tmp_c)),
            "ephemeral temp dir must not be re-exposed separately; profile:\n{profile}"
        );
        assert!(
            profile[deny_idx..].contains(&format!("(subpath \"{}\")", workspace_c)),
            "workspace should be re-exposed after the deny; profile:\n{profile}"
        );
    }
}
