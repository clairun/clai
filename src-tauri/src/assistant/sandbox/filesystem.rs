//! Compile filesystem identity, isolation and additive access once, before execution.
//! Backends lower this plan; they must not infer destinations from host symlinks.
use super::profile::{workspace_mask, SandboxPathAccess, SandboxPathGrant};
use crate::config::{FilesystemPathAccess, FilesystemPathGrant};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// CLAI's own state in a workspace: its policy (`config.json`), the
/// conversation history (`data.sqlite`) and images, all written by the app
/// from outside the sandbox.
const STATE_DIR: &str = ".clai";
/// The part of [`STATE_DIR`] the Main writes: its memory, which the app
/// creates before each command.
const MEMORY_DIR: &str = "memory";
/// The app directory's entry holding each shared agent definition's craft.
/// Only a member's own craft is reachable, by that member alone.
const AGENTS_DIR: &str = "agents";
/// The app directory's entry holding the credentials file, used when no
/// system keyring is available.
pub(crate) const CREDENTIALS_DIR: &str = "credentials";
/// The app directory's entry holding the core's lock and the socket its
/// clients connect to. A shell that reached it could act as the user.
pub(crate) const RUN_DIR: &str = "run";
/// The entries of the app directory no shell reaches, whatever the grants.
const PRIVATE_DIRS: [&str; 2] = [CREDENTIALS_DIR, RUN_DIR];
/// Project configuration the provider CLIs (Claude Code, Codex, OpenCode)
/// read from their working directory, the workspace root. They run outside
/// the sandbox, so the shell may only read these, like [`STATE_DIR`]:
/// otherwise a command could plant a hook that the next CLI run executes on
/// the host.
pub(crate) const CLI_PROJECT_CONFIG: &[&str] = &[
    ".claude",
    ".mcp.json",
    ".codex",
    "opencode.json",
    "opencode.jsonc",
    ".opencode",
];
/// The directories of [`CLI_PROJECT_CONFIG`]. A mount can only cover a path
/// that exists, so they are created before each command; the files cannot be
/// created empty without breaking the CLIs, which are told to ignore them
/// instead.
pub(crate) const CLI_PROJECT_CONFIG_DIRS: &[&str] = &[".claude", ".codex", ".opencode"];

#[derive(Debug, Clone)]
pub struct EffectiveFilesystemPolicy {
    pub workspace_root: PathBuf,
    pub path_grants: Vec<SandboxPathGrant>,
    pub mask: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// CLAI's own state, reachable by the shell or not: the app directory
    /// (`~/.clai`), where its symlinks lead, and the workspace's `.clai`.
    /// Other workspaces' `.clai` are recognised by their place in a workspace
    /// directory; see [`Self::is_read_only_state`].
    state: Vec<PathBuf>,
    /// The state under a writable root. The shell may only read it, so an
    /// agent cannot rewrite its own policy, its history or the agent
    /// definitions every workspace shares.
    #[cfg_attr(
        not(any(test, target_os = "linux", target_os = "macos")),
        expect(dead_code, reason = "only the Linux and macOS sandboxes read it")
    )]
    pub read_only_state: Vec<PathBuf>,
    /// Each writable root that holds read-only state and the directories
    /// between them. Renaming one would carry the state away and free its path
    /// to be recreated, so they must not move.
    #[cfg_attr(
        not(any(test, target_os = "linux", target_os = "macos")),
        expect(dead_code, reason = "only the Linux and macOS sandboxes read it")
    )]
    pub pinned: Vec<PathBuf>,
    /// The memory the agent writes: the Main's inside its read-only `.clai`,
    /// or a member's craft inside the read-only app directory.
    pub memory: Option<PathBuf>,
    /// What no shell reaches, as the workspace directory by [`Self::mask`]:
    /// the agents' craft folders, where a member's own craft is re-exposed,
    /// and [`PRIVATE_DIRS`]. Hidden whenever they exist.
    #[cfg(any(unix, test))]
    pub hidden: Vec<PathBuf>,
    /// The agents' craft folders, resolved, whether or not a root exposes
    /// them.
    agents: Option<PathBuf>,
    /// [`PRIVATE_DIRS`], resolved, whether or not they exist.
    private: Vec<PathBuf>,
    /// A file or socket can be refused by direct lookups, but a directory
    /// mask cannot hide it. Only shell preparation needs to stop.
    #[cfg(unix)]
    pub unmaskable_entry: Option<PathBuf>,
}

impl EffectiveFilesystemPolicy {
    /// The Main's policy without an app directory, for tests; the app
    /// compiles through [`Self::from_config`].
    #[cfg(test)]
    pub fn compile(
        workspace: &Path,
        grants: &[SandboxPathGrant],
        home: Option<&Path>,
    ) -> Result<Self, String> {
        Self::compile_in(workspace, grants, home, None)
    }

    /// [`Self::compile`] with the app's own directory (`~/.clai`) given.
    #[cfg(test)]
    pub(crate) fn compile_in(
        workspace: &Path,
        grants: &[SandboxPathGrant],
        home: Option<&Path>,
        clai_home: Option<&Path>,
    ) -> Result<Self, String> {
        Self::compile_with(workspace, grants, home, clai_home, None)
    }

    /// [`Self::compile_in`] for a member whose craft is `craft`, or for the
    /// Main when `None`. A member's craft is writable and the workspace's
    /// `.clai/memory` read-only; the Main's memory the other way round.
    pub(crate) fn compile_with(
        workspace: &Path,
        grants: &[SandboxPathGrant],
        home: Option<&Path>,
        clai_home: Option<&Path>,
        craft: Option<&Path>,
    ) -> Result<Self, String> {
        // Derive isolation from the configured container BEFORE resolving the workspace.
        let mask = workspace_mask(workspace, home)
            .map(|p| resolve(&p))
            .transpose()?;
        let workspace_root = resolve(workspace)?;
        let home = home.map(resolve).transpose()?;
        // An app directory, or an entry of it, that cannot be looked up is an
        // error, not an absent one: the policy would not know what to protect.
        // `components` drops a trailing slash, which would hide a dangling link.
        let app = clai_home
            .map(|path| resolve(&path.components().collect::<PathBuf>()))
            .transpose()?;
        let agents = app
            .as_deref()
            .map(|app| try_target(app.join(AGENTS_DIR)))
            .transpose()?
            .flatten();
        let mut hidden: Vec<_> = agents.iter().cloned().collect();
        let mut private = Vec::new();
        #[cfg(unix)]
        let mut unmaskable_entry = None;
        if let Some(app) = &app {
            for name in PRIVATE_DIRS {
                let entry = app.join(name);
                // Drop grants even before the app creates the directory.
                let Some(path) = try_target(entry.clone())? else {
                    private.push(entry);
                    continue;
                };
                // Ordinary entries may also resolve to another spelling on a
                // case-insensitive volume. Use the same identity as grants.
                let path = if path == entry { resolve(&path)? } else { path };
                if path.is_dir() {
                    hidden.push(path.clone());
                } else {
                    #[cfg(unix)]
                    {
                        unmaskable_entry = clai_home.map(|home| home.join(name));
                    }
                }
                private.push(path);
            }
        }
        let mut path_grants = resolve_grants(grants, &workspace_root, agents.as_slice(), &private);
        let own_state = target(workspace_root.join(STATE_DIR));
        let mut state = Vec::new();
        if let Some(app) = app {
            let links = link_targets(&app)?;
            state.push(app);
            state.extend(links);
        }
        state.extend(state_entries(&workspace_root));
        let member = craft.is_some();
        // An automatic grant must not reopen a private directory through
        // a profile link, even when it points at the member's own craft.
        let memory = memory_dir(craft, agents.as_deref(), own_state)
            .filter(|memory| !private.iter().any(|dir| memory.starts_with(dir)));
        let containers = containers(&workspace_root, mask.as_deref());
        // A grant inside the state must not make it writable again.
        for grant in &mut path_grants {
            if is_state(&grant.host_path, &state, &containers, memory.as_deref()) {
                grant.access = SandboxPathAccess::ReadOnly;
            }
        }
        let mut writes = vec![workspace_root.clone()];
        writes.extend(
            path_grants
                .iter()
                .filter(|g| g.access == SandboxPathAccess::ReadWrite)
                .map(|g| g.host_path.clone()),
        );
        let candidates = protection_candidates(&state, &writes, &containers, mask.as_deref());
        // A linked workspace .clai must already be reachable before we restore
        // its memory. A member's own craft is an independent grant.
        let memory = memory.filter(|memory| {
            member
                || candidates.iter().any(|s| {
                    memory.starts_with(s)
                        && writes.iter().any(|w| authorizes(w, s, mask.as_deref()))
                })
        });
        // The walk from the workspace stops at .clai. Resume at the actual
        // writable directory so a profile inside it cannot move with a parent.
        if let Some(root) = memory.as_ref().filter(|root| !writes.contains(root)) {
            writes.push(root.clone());
        }
        path_grants.retain(|g| {
            g.access == SandboxPathAccess::ReadWrite
                || !writes
                    .iter()
                    .any(|w| authorizes(w, &g.host_path, mask.as_deref()))
        });
        let (mut read_only_state, pinned) = protect(candidates, &writes, mask.as_deref());
        // The mask already refuses writes there; a read-only bind over it
        // would expose it again.
        read_only_state.retain(|path| !hidden.iter().any(|h| path.starts_with(h)));
        Ok(Self {
            workspace_root,
            path_grants,
            mask,
            home,
            state,
            read_only_state,
            pinned,
            memory,
            #[cfg(any(unix, test))]
            hidden,
            agents,
            private,
            #[cfg(unix)]
            unmaskable_entry,
        })
    }

    /// The policy for the agent's saved grants: a member's when `craft` is
    /// its craft, the Main's when `None`.
    pub fn from_config(
        workspace: &Path,
        grants: &[FilesystemPathGrant],
        home: Option<&Path>,
        clai_home: &Path,
        craft: Option<&Path>,
    ) -> Result<Self, String> {
        let grants = grants
            .iter()
            .map(|g| {
                Ok(SandboxPathGrant {
                    host_path: resolve_configured_path(&g.path)?,
                    access: match g.access {
                        FilesystemPathAccess::ReadOnly => SandboxPathAccess::ReadOnly,
                        FilesystemPathAccess::ReadWrite => SandboxPathAccess::ReadWrite,
                    },
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Self::compile_with(workspace, &grants, home, Some(clai_home), craft)
    }

    /// Whether writing `path` would change CLAI's own state: the app directory
    /// outside its workspace directories, or any workspace's `.clai` but the
    /// agent's memory, whether it exists yet or not. Grants do not matter, so
    /// a write grant there is lowered to read-only or refused up front even
    /// while the agent cannot reach the path at all.
    pub fn is_read_only_state(&self, path: &Path) -> bool {
        let containers = containers(&self.workspace_root, self.mask.as_deref());
        is_state(path, &self.state, &containers, self.memory.as_deref())
    }

    /// Whether `path` lies among the agents' craft folders, which no grant
    /// reaches: a member reaches its own without one.
    pub fn is_agents_craft(&self, path: &Path) -> bool {
        self.agents.as_deref().is_some_and(|a| path.starts_with(a))
    }

    /// Whether `path` lies in one of [`PRIVATE_DIRS`], which no grant
    /// reaches.
    pub fn is_private(&self, path: &Path) -> bool {
        self.private.iter().any(|dir| path.starts_with(dir))
    }

    /// Reclaiming a tree that contains a private directory would also
    /// reclaim that directory. A tree inside one would expose its contents.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn overlaps_private(&self, tree: &Path) -> bool {
        self.is_private(tree) || self.private.iter().any(|dir| dir.starts_with(tree))
    }

    /// Query an absolute, resolved path (the form returned by grant requests).
    pub fn covers(&self, path: &Path, access: FilesystemPathAccess) -> bool {
        // A private child can still lie inside otherwise writable memory.
        if self.is_private(path) {
            return false;
        }
        if self.memory.as_deref().is_some_and(|m| path.starts_with(m)) {
            return true;
        }
        if self.is_agents_craft(path) {
            return false;
        }
        authorizes(&self.workspace_root, path, self.mask.as_deref())
            || self.path_grants.iter().any(|g| {
                authorizes(&g.host_path, path, self.mask.as_deref())
                    && (g.access == SandboxPathAccess::ReadWrite
                        || access == FilesystemPathAccess::ReadOnly)
            })
    }

    /// The resolved form of `requested`, relative to the workspace or absolute,
    /// when the agent may read it.
    pub fn authorize_read(&self, requested: &str) -> Result<PathBuf, String> {
        let raw = Path::new(requested);
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.workspace_root.join(raw)
        };
        let path = resolve(&normalize_path(path))?;
        if self.covers(&path, FilesystemPathAccess::ReadOnly) {
            Ok(path)
        } else {
            Err(format!(
                "Path {} is outside the agent's allowed filesystem grants",
                path.display()
            ))
        }
    }

    /// The ordered operations a mount-based backend applies. Only the Linux
    /// bwrap backend lowers these; macOS reads the resolved fields directly
    /// and Windows runs commands unsandboxed.
    ///
    /// Mounts are explicit and deeper mounts win: masks come first at equal
    /// depth, then read-only and writable binds, and read-only state last. So
    /// the workspace stays writable inside a read-only `~/.clai`, the Main's
    /// memory inside its read-only `.clai`, and a member's craft inside the
    /// hidden agents directory.
    #[cfg(any(target_os = "linux", test))]
    pub fn operations(&self) -> Vec<FilesystemOperation<'_>> {
        let mut ops = vec![FilesystemOperation::Expose {
            path: &self.workspace_root,
            access: SandboxPathAccess::ReadWrite,
            required: true,
        }];
        ops.extend(
            self.path_grants
                .iter()
                .map(|g| FilesystemOperation::Expose {
                    path: &g.host_path,
                    access: g.access,
                    required: false,
                }),
        );
        ops.extend(
            self.mask
                .iter()
                .chain(&self.hidden)
                .map(|path| FilesystemOperation::Mask(path)),
        );
        ops.extend(
            self.read_only_state
                .iter()
                .map(|path| FilesystemOperation::Protect(path)),
        );
        // A mount point cannot be renamed. Bind pinned directories and memory
        // once, even when a grant already mounts the same path.
        ops.extend(
            self.pinned
                .iter()
                .chain(self.memory.iter().filter(|dir| !self.pinned.contains(dir)))
                .filter(|path| {
                    **path != self.workspace_root
                        && !self.path_grants.iter().any(|g| g.host_path == **path)
                })
                .map(|path| FilesystemOperation::Expose {
                    path,
                    access: SandboxPathAccess::ReadWrite,
                    required: false,
                }),
        );
        // Neither the workspace nor a bind that pins state may open a
        // hole in a private mask, even at the same depth.
        ops.retain(|op| match op {
            FilesystemOperation::Expose { path, .. } => !self.is_private(path),
            _ => true,
        });
        ops.sort_by_key(|op| match op {
            FilesystemOperation::Mask(path) => (path.components().count(), 0),
            FilesystemOperation::Protect(path) => (path.components().count(), 3),
            FilesystemOperation::Expose { path, access, .. } => (
                path.components().count(),
                if *access == SandboxPathAccess::ReadWrite {
                    2
                } else {
                    1
                },
            ),
        });
        ops
    }
}

#[derive(Debug)]
#[cfg(any(target_os = "linux", test))]
pub enum FilesystemOperation<'a> {
    Mask(&'a Path),
    /// Bind read-only over a writable root: CLAI's own state.
    Protect(&'a Path),
    Expose {
        path: &'a Path,
        access: SandboxPathAccess,
        required: bool,
    },
}

pub(crate) fn resolve(path: &Path) -> Result<PathBuf, String> {
    resolve_symlinks_through_existing_ancestor(path).map_err(|e| unresolved(path, &e))
}

fn unresolved(path: &Path, error: &std::io::Error) -> String {
    format!(
        "Path {} resolves outside the agent's allowed filesystem grants or cannot be resolved: {}",
        path.display(),
        error
    )
}

fn resolve_grants(
    grants: &[SandboxPathGrant],
    workspace_root: &Path,
    agents: &[PathBuf],
    private: &[PathBuf],
) -> Vec<SandboxPathGrant> {
    let mut path_grants = Vec::new();
    for grant in grants {
        // Optional grants may go stale (including dangling symlinks). Never
        // substitute the unresolved spelling: omit access rather than fail
        // unrelated workspace commands or prevent recovery grant requests.
        let host_path = match resolve(&grant.host_path) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(path = %grant.host_path.display(), %error, "Skipping unresolvable optional filesystem grant");
                continue;
            }
        };
        // No grant reaches into the agents' craft folders, not even the
        // member's own, which is exposed below, nor into a private one.
        let mut unreachable = agents.iter().chain(private);
        if host_path == workspace_root || unreachable.any(|d| host_path.starts_with(d)) {
            continue;
        }
        let resolved = SandboxPathGrant {
            host_path,
            access: grant.access,
        };
        if !path_grants.contains(&resolved) {
            path_grants.push(resolved);
        }
    }
    path_grants
}

fn authorizes(root: &Path, candidate: &Path, mask: Option<&Path>) -> bool {
    candidate.starts_with(root) && !grant_masked_for_candidate(root, candidate, mask)
}
pub(crate) fn grant_masked_for_candidate(
    root: &Path,
    candidate: &Path,
    mask: Option<&Path>,
) -> bool {
    mask.is_some_and(|m| candidate.starts_with(m) && m.starts_with(root) && m != root)
}

/// The memory the agent writes: a member's `craft`, or the Main's memory in
/// the workspace's `state`.
fn memory_dir(
    craft: Option<&Path>,
    agents: Option<&Path>,
    state: Option<PathBuf>,
) -> Option<PathBuf> {
    match craft {
        // Created by the app before each command; a symlink in its place, or
        // in the member's folder's, would expose wherever it leads.
        Some(dir) => {
            let id = dir.parent()?.file_name()?;
            let own = agents?.join(id).join(dir.file_name()?);
            (resolve(dir).ok()? == own && own.is_dir()).then_some(own)
        }
        None => state
            .map(|state| state.join(MEMORY_DIR))
            .filter(|memory| fs::symlink_metadata(memory).is_ok_and(|m| m.is_dir())),
    }
}

/// The directories that hold workspaces: the workspace's parent and the
/// masked container, usually the same one.
fn containers(workspace_root: &Path, mask: Option<&Path>) -> Vec<PathBuf> {
    workspace_root
        .parent()
        .into_iter()
        .chain(mask)
        .map(Path::to_path_buf)
        .collect()
}

/// See [`EffectiveFilesystemPolicy::is_read_only_state`].
fn is_state(path: &Path, state: &[PathBuf], containers: &[PathBuf], memory: Option<&Path>) -> bool {
    if memory.is_some_and(|memory| path.starts_with(memory)) {
        return false;
    }
    if containers.iter().any(|container| {
        path.strip_prefix(container).is_ok_and(|rest| {
            rest.components()
                .nth(1)
                .is_some_and(|name| is_state_entry(name.as_os_str()))
        })
    }) {
        return true;
    }
    // The deepest match wins: the workspaces inside the app directory hold
    // the user's files.
    let depth = |roots: &[PathBuf]| {
        roots
            .iter()
            .filter(|root| path.starts_with(root))
            .map(|root| root.components().count())
            .max()
    };
    depth(state) > depth(containers)
}

/// Other workspaces' `.clai` are looked up only when a write grant exists,
/// which spares the common case a directory scan. A write grant on the
/// masked workspace directory itself makes that directory read-only too, so
/// no workspace can be planted in it; its workspaces stay writable, as each is
/// pinned on the way to its `.clai`.
fn protection_candidates(
    state: &[PathBuf],
    writes: &[PathBuf],
    containers: &[PathBuf],
    mask: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = state.to_vec();
    if writes.len() > 1 {
        for container in containers {
            candidates.extend(
                entries(container)
                    .filter_map(target)
                    .flat_map(|workspace| state_entries(&workspace)),
            );
        }
        if let Some(mask) = mask.filter(|mask| writes.iter().any(|root| root == mask)) {
            candidates.push(mask.to_path_buf());
        }
    }
    candidates
}

/// The state a writable root covers, sorted, and what must not move: each
/// such root and the directories below it on the way to the state, up to the
/// first read-only one. A directory bind is used rather than one per entry,
/// so entries created later, and files the app replaces by renaming, stay
/// covered.
fn protect(
    mut protected: Vec<PathBuf>,
    writes: &[PathBuf],
    mask: Option<&Path>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    protected.retain(|path| writes.iter().any(|root| authorizes(root, path, mask)));
    protected.sort();
    protected.dedup();
    let mut pinned = Vec::new();
    for path in &protected {
        for root in writes
            .iter()
            .filter(|root| *root != path && authorizes(root, path, mask))
        {
            let mut between: Vec<&Path> = path
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != root.as_path())
                .collect();
            between.reverse();
            pinned.push(root.clone());
            pinned.extend(
                between
                    .into_iter()
                    .take_while(|dir| !protected.iter().any(|p| p == dir))
                    .map(Path::to_path_buf),
            );
        }
    }
    pinned.sort();
    pinned.dedup();
    (protected, pinned)
}

/// Whether a workspace entry is read-only to the shell: CLAI state or CLI
/// project configuration.
fn is_state_entry(name: &std::ffi::OsStr) -> bool {
    name == STATE_DIR || CLI_PROJECT_CONFIG.iter().any(|entry| name == *entry)
}

/// The existing read-only entries of `workspace`, where writes to them land.
fn state_entries(workspace: &Path) -> Vec<PathBuf> {
    std::iter::once(STATE_DIR)
        .chain(CLI_PROJECT_CONFIG.iter().copied())
        .filter_map(|name| target(workspace.join(name)))
        .collect()
}

/// Creates the missing [`PRIVATE_DIRS`], owner-only, so the sandbox can hide
/// them before the app first writes there.
#[cfg(unix)]
pub(crate) fn ensure_private_dirs(clai_home: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    for name in PRIVATE_DIRS {
        let dir = clai_home.join(name);
        if fs::symlink_metadata(&dir).is_ok() {
            continue;
        }
        if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&dir) {
            tracing::warn!(path = %dir.display(), %error, "Could not create a private directory");
        }
    }
}

/// Creates the missing [`CLI_PROJECT_CONFIG_DIRS`] of the workspace, so the
/// sandbox binds them read-only and a command cannot create them.
pub(crate) fn ensure_cli_project_config_dirs(workspace_root: &Path) {
    for name in CLI_PROJECT_CONFIG_DIRS {
        let dir = workspace_root.join(name);
        if fs::symlink_metadata(&dir).is_ok() {
            continue;
        }
        if let Err(error) = fs::create_dir(&dir) {
            tracing::warn!(path = %dir.display(), %error, "Could not create a CLI project configuration directory; the shell can create it");
        }
    }
}

/// The absolute `path` as a relative one: from the current directory up to
/// `/`, then down.
#[cfg(all(test, unix))]
pub(crate) fn from_current_dir(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let up: PathBuf = cwd.ancestors().skip(1).map(|_| "..").collect();
    up.join(path.strip_prefix("/").unwrap())
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

/// Where writes to the symlinks directly inside the app directory land.
/// Empty when the app directory is missing.
fn link_targets(app: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(app) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unresolved(app, &error)),
    };
    let mut targets = Vec::new();
    for entry in entries {
        let path = entry.map_err(|error| unresolved(app, &error))?.path();
        // Anything but a symlink is its own target.
        targets.extend(try_target(path.clone())?.filter(|target| *target != path));
    }
    Ok(targets)
}

/// Where writes to `path` land: `path`, or its target when it is a symlink.
/// `None` when it is missing; an error when that cannot be told or the symlink
/// cannot be resolved, as when it is dangling.
fn try_target(path: PathBuf) -> Result<Option<PathBuf>, String> {
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_symlink() => resolve(&path).map(Some),
        Ok(_) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unresolved(&path, &error)),
    }
}

/// [`try_target`], with `None` for an error too.
fn target(path: PathBuf) -> Option<PathBuf> {
    try_target(path).ok().flatten()
}

/// Resolve `path` through symlinks so a requested shell working directory is
/// checked by where it actually lands, not by its spelling.
///
/// The nearest existing ancestor (or the path itself) is canonicalized and the
/// not-yet-existing tail is re-appended unchanged; nothing is created. An
/// existing component that cannot be resolved (for example, a dangling
/// symlink) is refused. If nothing along the path exists, no symlink can be
/// involved and the path is returned as is.
pub(crate) fn resolve_symlinks_through_existing_ancestor(path: &Path) -> std::io::Result<PathBuf> {
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut ancestor = path;
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let mut resolved = ancestor.canonicalize()?;
                for name in missing.iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            return Ok(path.to_path_buf());
        };
        missing.push(name);
        ancestor = parent;
    }
}

pub(crate) fn resolve_configured_path(path: &str) -> Result<PathBuf, String> {
    let raw = Path::new(path);
    if raw.is_absolute() {
        Ok(normalize_path(raw.to_path_buf()))
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("Failed to resolve current directory: {}", e))?;
        Ok(normalize_path(cwd.join(raw)))
    }
}

pub(crate) fn normalize_path(path: PathBuf) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

/// Render a path for agent-facing tool output.
///
/// On Windows the agent's `bash_exec` runs inside Git Bash, where `\` is an
/// escape character, so paths handed to the model must use `/` to round-trip
/// back into shell commands. We also strip the `\\?\` verbatim prefix that
/// `std::fs::canonicalize` adds, leaving clean `C:/Users/...` paths that Git
/// Bash accepts.
///
/// On Unix the path is returned verbatim: `\` is a legal byte in a filename,
/// so rewriting it would corrupt names.
pub(crate) fn agent_path_string(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(s.as_ref());
        trimmed.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(path: &Path, access: SandboxPathAccess) -> SandboxPathGrant {
        SandboxPathGrant {
            host_path: path.to_path_buf(),
            access,
        }
    }

    #[test]
    fn additive_grants_fold_reads_and_preserve_write_upgrades() {
        use SandboxPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("ws");
        let data = root.join("data");
        let unrelated = root.join("database");
        let policy = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[
                grant(&workspace, ReadOnly),
                grant(&workspace.join("docs"), ReadOnly),
                grant(&data, ReadWrite),
                grant(&data, ReadWrite),
                grant(&data.join("docs"), ReadOnly),
                grant(&unrelated, ReadOnly),
                grant(&unrelated.join("scratch"), ReadWrite),
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            policy.path_grants,
            vec![
                grant(&data, ReadWrite),
                grant(&unrelated, ReadOnly),
                grant(&unrelated.join("scratch"), ReadWrite),
            ]
        );
        assert!(policy.covers(&workspace.join("docs"), FilesystemPathAccess::ReadWrite));
        assert!(policy.covers(&data.join("docs"), FilesystemPathAccess::ReadWrite));
        assert!(policy.covers(&unrelated, FilesystemPathAccess::ReadOnly));
        assert!(policy.covers(&unrelated.join("child"), FilesystemPathAccess::ReadOnly));
        assert!(!policy.covers(&unrelated, FilesystemPathAccess::ReadWrite));
        assert!(policy.covers(&unrelated.join("scratch"), FilesystemPathAccess::ReadWrite));
        assert!(!policy.covers(&root.join("elsewhere"), FilesystemPathAccess::ReadOnly));
    }

    #[test]
    fn mask_blocks_broad_grants_but_preserves_explicit_siblings_and_container() {
        use SandboxPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let container = home.join(".clai/workspaces");
        let workspace = container.join("own");
        let sibling = container.join("other");
        for broad_access in [ReadOnly, ReadWrite] {
            let policy = EffectiveFilesystemPolicy::compile(
                &workspace,
                &[grant(&home, broad_access)],
                Some(&home),
            )
            .unwrap();
            assert_eq!(policy.mask.as_ref(), Some(&container));
            assert!(!policy.covers(&sibling, FilesystemPathAccess::ReadOnly));
            for id in ["own", "other"] {
                assert!(!policy.covers(
                    &container.join(".scratch").join(id),
                    FilesystemPathAccess::ReadOnly
                ));
            }
            assert!(policy.covers(&workspace.join("notes"), FilesystemPathAccess::ReadWrite));
            assert!(policy.covers(&home.join(".gitconfig"), FilesystemPathAccess::ReadOnly));
            let explicit = EffectiveFilesystemPolicy::compile(
                &workspace,
                &[grant(&home, broad_access), grant(&sibling, ReadOnly)],
                Some(&home),
            )
            .unwrap();
            assert!(explicit.path_grants.contains(&grant(&sibling, ReadOnly)));
            assert!(explicit.covers(&sibling, FilesystemPathAccess::ReadOnly));
            assert!(!explicit.covers(&sibling, FilesystemPathAccess::ReadWrite));
        }
        for write_root in [&sibling, &container] {
            let policy = EffectiveFilesystemPolicy::compile(
                &workspace,
                &[
                    grant(write_root, ReadWrite),
                    grant(&sibling.join("notes"), ReadOnly),
                ],
                Some(&home),
            )
            .unwrap();
            assert_eq!(policy.path_grants, vec![grant(write_root, ReadWrite)]);
            assert!(policy.covers(&sibling.join("notes"), FilesystemPathAccess::ReadWrite));
        }
    }

    #[test]
    fn operations_mask_before_equal_depth_grants_and_write_after_read() {
        use SandboxPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let container = home.join(".clai/workspaces");
        let workspace = container.join("own");
        let policy = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[grant(&home, ReadOnly), grant(&container, ReadWrite)],
            Some(&home),
        )
        .unwrap();
        let operations = policy.operations();
        assert!(matches!(operations.as_slice(), [
            FilesystemOperation::Expose { path: a, access: ReadOnly, required: false },
            FilesystemOperation::Mask(b),
            FilesystemOperation::Expose { path: c, access: ReadWrite, required: false },
            FilesystemOperation::Protect(e),
            FilesystemOperation::Expose { path: d, access: ReadWrite, required: true },
        ] if *a == home && *b == container && *c == container && *e == container && *d == workspace));
    }

    /// `<base>/home/.clai/workspaces/{own,other}`, each with its `.clai`, and
    /// the app's config and skills.
    struct ClaiLayout {
        _temp: tempfile::TempDir,
        base: PathBuf,
        home: PathBuf,
        app: PathBuf,
        container: PathBuf,
        workspace: PathBuf,
        sibling: PathBuf,
        state: PathBuf,
    }

    impl ClaiLayout {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let home = base.join("home");
            let app = home.join(".clai");
            let container = app.join("workspaces");
            let workspace = container.join("own");
            let sibling = container.join("other");
            let state = workspace.join(".clai");
            for dir in [
                state.join("memory"),
                sibling.join(".clai"),
                app.join("skills"),
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(app.join("config.json"), "{}").unwrap();
            Self {
                _temp: temp,
                base,
                home,
                app,
                container,
                workspace,
                sibling,
                state,
            }
        }

        fn compile(&self, grants: &[SandboxPathGrant]) -> EffectiveFilesystemPolicy {
            EffectiveFilesystemPolicy::compile_in(
                &self.workspace,
                grants,
                Some(&self.home),
                Some(&self.app),
            )
            .unwrap()
        }
    }

    /// E1: the provider CLIs run on the host in the workspace and load project
    /// configuration from it, so the shell may only read that configuration,
    /// in its own workspace and in another one a write grant reaches.
    #[test]
    fn cli_project_config_is_read_only_state() {
        let layout = ClaiLayout::new();
        let ClaiLayout {
            workspace,
            sibling,
            state,
            ..
        } = &layout;
        ensure_cli_project_config_dirs(workspace);
        fs::write(workspace.join(".mcp.json"), "{}").unwrap();
        fs::create_dir(sibling.join(".codex")).unwrap();
        for dir in [".claude", ".codex", ".opencode"] {
            assert!(workspace.join(dir).is_dir(), "{dir}");
        }
        assert!(!workspace.join("opencode.json").exists());

        let policy = layout.compile(&[]);
        let mut expected = vec![
            state.clone(),
            workspace.join(".claude"),
            workspace.join(".codex"),
            workspace.join(".mcp.json"),
            workspace.join(".opencode"),
        ];
        expected.sort();
        assert_eq!(policy.read_only_state, expected);
        for name in CLI_PROJECT_CONFIG {
            assert!(policy.is_read_only_state(&workspace.join(name)), "{name}");
            assert!(
                policy.is_read_only_state(&workspace.join(name).join("x")),
                "{name}"
            );
        }
        assert!(!policy.is_read_only_state(&workspace.join("notes")));
        assert!(!policy.is_read_only_state(&workspace.join("src/.claude.bak")));

        let granted = layout.compile(&[grant(sibling, SandboxPathAccess::ReadWrite)]);
        assert!(granted.read_only_state.contains(&sibling.join(".codex")));
        assert!(granted.is_read_only_state(&sibling.join(".claude/settings.json")));
    }

    #[test]
    fn missing_cli_config_dirs_are_created_and_existing_entries_kept() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        fs::write(workspace.join(".claude"), "a file").unwrap();
        ensure_cli_project_config_dirs(workspace);
        assert_eq!(
            fs::read_to_string(workspace.join(".claude")).unwrap(),
            "a file"
        );
        assert!(workspace.join(".codex").is_dir());
        assert!(workspace.join(".opencode").is_dir());
        for file in [".mcp.json", "opencode.json", "opencode.jsonc"] {
            assert!(!workspace.join(file).exists(), "{file}");
        }
    }

    #[test]
    fn clai_state_refuses_write_grants_whether_the_shell_reaches_it_or_not() {
        let layout = ClaiLayout::new();
        let ClaiLayout {
            home,
            app,
            container,
            workspace,
            sibling,
            state,
            ..
        } = &layout;
        // Read grants leave only the workspace's own state to protect, but
        // every piece of state is refused write grants, existing or not.
        let policy = layout.compile(&[grant(home, SandboxPathAccess::ReadOnly)]);
        assert_eq!(policy.read_only_state, vec![state.clone()]);
        assert_eq!(policy.pinned, vec![workspace.clone()]);
        assert_eq!(policy.memory, Some(state.join("memory")));
        for path in [
            state.join("config.json"),
            app.join("config.json"),
            app.join("skills/new/SKILL.md"),
            app.join("new"),
            sibling.join(".clai/config.json"),
            container.join("planted/.clai"),
        ] {
            assert!(policy.is_read_only_state(&path), "{path:?}");
        }
        for path in [
            state.join("memory/notes.md"),
            workspace.join("notes.md"),
            sibling.join("notes.md"),
            container.clone(),
            home.join("notes.md"),
        ] {
            assert!(!policy.is_read_only_state(&path), "{path:?}");
        }
    }

    #[test]
    fn clai_state_is_read_only_under_every_write_root_except_memory() {
        use SandboxPathAccess::ReadWrite;
        let layout = ClaiLayout::new();
        let ClaiLayout {
            base,
            home,
            app,
            container,
            workspace,
            sibling,
            state,
            ..
        } = &layout;
        let compile = |grants: &[SandboxPathGrant]| layout.compile(grants);

        // A write grant on home makes the whole app directory read-only, not
        // its entries one by one; the masked siblings stay out of reach.
        let policy = compile(&[grant(home, ReadWrite)]);
        assert_eq!(policy.read_only_state, vec![app.clone(), state.clone()]);
        assert_eq!(policy.pinned, vec![home.clone(), workspace.clone()]);

        // A write grant above home pins home itself.
        let policy = compile(&[grant(base, ReadWrite)]);
        assert_eq!(
            policy.pinned,
            vec![base.clone(), home.clone(), workspace.clone()]
        );

        // A write grant on the workspace directory makes it read-only too and
        // pins every workspace in it, and grants inside some state never make
        // it writable. Each read-only bind follows its write root.
        let policy = compile(&[
            grant(home, ReadWrite),
            grant(container, ReadWrite),
            grant(sibling, ReadWrite),
            grant(&state.join("config.json"), ReadWrite),
            grant(&app.join("config.json"), ReadWrite),
        ]);
        assert_eq!(
            policy.read_only_state,
            vec![
                app.clone(),
                container.clone(),
                sibling.join(".clai"),
                state.clone(),
            ]
        );
        assert_eq!(
            policy.pinned,
            vec![
                home.clone(),
                container.clone(),
                sibling.clone(),
                workspace.clone()
            ]
        );
        let operations = policy.operations();
        let protect = |path: &Path| {
            operations
                .iter()
                .position(|op| matches!(op, FilesystemOperation::Protect(p) if *p == path))
                .unwrap()
        };
        let write = |path: &Path| {
            operations
                .iter()
                .position(|op| {
                    matches!(op, FilesystemOperation::Expose { path: p, access: ReadWrite, .. } if *p == path)
                })
                .unwrap()
        };
        assert!(write(home) < protect(app));
        assert!(protect(app) < write(container));
        assert!(write(container) < protect(container));
        assert!(protect(container) < write(sibling));
        assert!(write(sibling) < protect(&sibling.join(".clai")));
        assert!(write(workspace) < protect(state));
        assert!(protect(state) < write(&state.join("memory")));
        for op in &operations {
            if let FilesystemOperation::Expose {
                path,
                access: ReadWrite,
                ..
            } = op
            {
                assert!(!policy.is_read_only_state(path), "{path:?} bound writable");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn nested_profile_pins_each_parent_once_even_with_overlapping_grants() {
        use SandboxPathAccess::ReadWrite;
        let layout = ClaiLayout::new();
        let memory = layout.state.join("memory");
        let group = memory.join("g");
        let notes = group.join("h");
        let app = notes.join("p");
        fs::create_dir_all(&app).unwrap();
        let link = layout.home.join("profile");
        std::os::unix::fs::symlink(&app, &link).unwrap();
        for grants in [
            vec![],
            vec![grant(&memory, ReadWrite), grant(&group, ReadWrite)],
        ] {
            let policy = EffectiveFilesystemPolicy::compile_in(
                &layout.workspace,
                &grants,
                Some(&layout.home),
                Some(&from_current_dir(&link)),
            )
            .unwrap();
            let ops = policy.operations();
            assert!(policy.read_only_state.contains(&app));
            for dir in [&memory, &group, &notes] {
                assert!(policy.pinned.contains(dir), "{policy:?}");
                let binds = ops.iter().filter(|op| {
                    matches!(
                        op,
                        FilesystemOperation::Expose { path, access: ReadWrite, .. } if *path == dir
                    )
                });
                assert_eq!(binds.count(), 1, "{dir:?}: {ops:?}");
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn only_folders_leading_to_the_profile_stay_in_place_in_memory() {
        use crate::assistant::sandbox::{
            run_command, SandboxCommand, SandboxEnv, SandboxNetworkMode, SandboxProfile,
            SandboxSessionBusMode,
        };
        for nested in [false, true] {
            let layout = ClaiLayout::new();
            let memory = layout.state.join("memory");
            let profile = memory.join("g/h/p");
            fs::create_dir_all(&profile).unwrap();
            fs::create_dir(memory.join("g/h/other")).unwrap();
            let app = if nested { &profile } else { &layout.app };
            let mut sandbox = SandboxProfile::for_test(
                layout.workspace.clone(),
                vec![],
                SandboxNetworkMode::Disabled,
                SandboxSessionBusMode::Deny,
                SandboxEnv::filtered_from_iter(
                    [("PATH", "/usr/bin:/bin")],
                    &layout.home,
                    SandboxSessionBusMode::Deny,
                ),
                None,
            );
            sandbox.filesystem = EffectiveFilesystemPolicy::compile_in(
                &layout.workspace,
                &[],
                Some(&layout.home),
                Some(app),
            )
            .unwrap();
            let script = "cd .clai/memory || exit 1
                mv g/h/other g/h/moved || exit 1
                echo note > g/h/note && echo parent > g/note || exit 1
                mv g/h g/inner && echo inner
                mv g outer && echo outer
                echo done";
            let command = SandboxCommand {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                cwd: layout.workspace.clone(),
                timeout_ms: 10_000,
                max_output_chars: 2_000,
                profile: sandbox,
            };
            let output = match run_command(command).await {
                #[cfg(target_os = "linux")]
                Err(error) if error.contains("Sandboxed shell is unavailable") => {
                    crate::assistant::sandbox::skip_without_bwrap(&error);
                    return;
                }
                result => result.unwrap(),
            };
            let expected = if nested {
                "done\n"
            } else {
                "inner\nouter\ndone\n"
            };
            assert_eq!(output.stdout, expected, "{output:?}");
            let group = memory.join(if nested { "g" } else { "outer" });
            assert_eq!(fs::read(group.join("note")).unwrap(), b"parent\n");
            let notes = group.join(if nested { "h" } else { "inner" });
            assert!(notes.join("p").is_dir() && notes.join("moved").is_dir());
            assert_eq!(fs::read(notes.join("note")).unwrap(), b"note\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn clai_state_is_protected_where_symlinks_lead_and_without_a_home_mask() {
        use SandboxPathAccess::ReadWrite;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let app = home.join(".clai");
        let container = app.join("workspaces");
        let workspace = container.join("own");
        let sibling = container.join("other");
        let state = workspace.join(".clai");
        let skills = home.join("dotfiles/skills");
        let notes = home.join("notes");
        for dir in [&state, &sibling.join(".clai"), &skills, &notes] {
            fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&skills, app.join("skills")).unwrap();
        std::os::unix::fs::symlink(&notes, state.join("memory")).unwrap();

        // A symlinked entry is protected where it leads; a symlinked memory is
        // not bound again, and writes through it land wherever it points.
        let policy = EffectiveFilesystemPolicy::compile_in(
            &workspace,
            &[grant(&home, ReadWrite)],
            Some(&home),
            Some(&app),
        )
        .unwrap();
        assert_eq!(
            policy.read_only_state,
            vec![app.clone(), state.clone(), skills.clone()]
        );
        assert!(policy.is_read_only_state(&skills.join("x/SKILL.md")));
        assert_eq!(policy.memory, None);

        // Without a mask (home unknown, or the app directory outside home) the
        // workspace directory is not hidden: it stays read-only under the app
        // directory, and nothing inside that is pinned writable.
        let policy = EffectiveFilesystemPolicy::compile_in(
            &workspace,
            &[grant(&home, ReadWrite)],
            None,
            Some(&app),
        )
        .unwrap();
        assert_eq!(
            policy.read_only_state,
            vec![app.clone(), sibling.join(".clai"), state.clone(), skills]
        );
        assert_eq!(
            policy.pinned,
            vec![home.clone(), workspace.clone(), home.join("dotfiles")]
        );
    }

    /// A member writes only its own craft and reads the workspace memory; no
    /// run reaches another agent's craft, whatever the grants, and the Main
    /// keeps the workspace memory writable.
    #[test]
    fn craft_is_the_members_alone() {
        use FilesystemPathAccess::{ReadOnly, ReadWrite};
        use SandboxPathAccess as Access;
        let layout = ClaiLayout::new();
        let ClaiLayout {
            home,
            app,
            workspace,
            state,
            ..
        } = &layout;
        let agents = app.join("agents");
        let own = agents.join("me/craft");
        let other = agents.join("other/craft");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&other).unwrap();
        let workspace_memory = state.join("memory");

        let grant_sets = [
            vec![],
            vec![grant(home, Access::ReadOnly)],
            vec![grant(home, Access::ReadWrite)],
            vec![grant(app, Access::ReadWrite)],
            vec![grant(&agents, Access::ReadOnly)],
            vec![
                grant(&other, Access::ReadWrite),
                grant(&own, Access::ReadOnly),
            ],
        ];
        for grants in &grant_sets {
            let member = EffectiveFilesystemPolicy::compile_with(
                workspace,
                grants,
                Some(home),
                Some(app),
                Some(&own),
            )
            .unwrap();
            let main = layout.compile(grants);
            for policy in [&member, &main] {
                assert!(!policy.covers(&other.join("x.md"), ReadOnly), "{grants:?}");
                assert!(policy.is_read_only_state(&other.join("x.md")), "{grants:?}");
                assert!(policy
                    .path_grants
                    .iter()
                    .all(|g| !g.host_path.starts_with(&agents)));
                assert!(policy.hidden.contains(&agents), "{grants:?}");
                let ops = policy.operations();
                let position =
                    |wanted: &dyn Fn(&FilesystemOperation) -> bool| ops.iter().position(wanted);
                assert!(
                    position(&|op| matches!(op, FilesystemOperation::Mask(p) if *p == agents))
                        .is_some(),
                    "{ops:?}"
                );
                assert!(
                    position(&|op| matches!(op,
                    FilesystemOperation::Expose { path, .. } | FilesystemOperation::Protect(path)
                        if path.starts_with(&agents) && !path.starts_with(&own)))
                    .is_none(),
                    "{ops:?}"
                );
            }

            assert_eq!(member.memory.as_ref(), Some(&own));
            assert!(member.covers(&own.join("lesson.md"), ReadWrite));
            assert!(!member.is_read_only_state(&own.join("lesson.md")));
            assert!(member.covers(&workspace_memory.join("state.md"), ReadOnly));
            assert!(member.is_read_only_state(&workspace_memory.join("state.md")));
            let ops = member.operations();
            let own_bind = ops.iter().position(|op| {
                matches!(op,
                FilesystemOperation::Expose { path, access: Access::ReadWrite, .. } if *path == own)
            });
            let mask = ops
                .iter()
                .position(|op| matches!(op, FilesystemOperation::Mask(p) if *p == agents));
            assert!(own_bind.is_some() && mask < own_bind, "{ops:?}");
            assert!(!ops.iter().any(|op| matches!(op,
                FilesystemOperation::Expose { path, .. } if *path == workspace_memory)));

            assert_eq!(main.memory.as_ref(), Some(&workspace_memory));
            assert!(!main.covers(&own.join("lesson.md"), ReadOnly));
            assert!(main.covers(&workspace_memory.join("state.md"), ReadWrite));
            assert!(!main.is_read_only_state(&workspace_memory.join("state.md")));
        }

        // A grant inside the workspace memory does not make it writable for a
        // member, and a missing own craft is simply not exposed.
        let member = EffectiveFilesystemPolicy::compile_with(
            workspace,
            &[grant(&workspace_memory, Access::ReadWrite)],
            Some(home),
            Some(app),
            Some(&agents.join("absent/craft")),
        )
        .unwrap();
        assert_eq!(member.memory, None);
        assert!(member.path_grants.is_empty());
        assert!(member.is_read_only_state(&workspace_memory));
    }

    #[cfg(unix)]
    #[test]
    fn private_directories_take_precedence_over_memory_and_craft() {
        use FilesystemPathAccess::{ReadOnly, ReadWrite};
        for name in PRIVATE_DIRS {
            let layout = ClaiLayout::new();
            let link = layout.app.join(name);
            let own = layout.app.join("agents/me/craft");
            let main = layout.state.join("memory");
            for (memory, craft) in [(&main, None), (&own, Some(own.as_path()))] {
                let child = memory.join("private");
                fs::create_dir_all(&child).unwrap();
                let parent = memory.parent().unwrap();
                // The grandparent is the workspace or the agents directory.
                for private in [memory.as_path(), parent, parent.parent().unwrap(), &child] {
                    std::os::unix::fs::symlink(private, &link).unwrap();
                    let policy = EffectiveFilesystemPolicy::compile_with(
                        &layout.workspace,
                        &[grant(&layout.home, SandboxPathAccess::ReadWrite)],
                        Some(&layout.home),
                        Some(&layout.app),
                        craft,
                    )
                    .unwrap();
                    let marker = child.join("marker");
                    for access in [ReadOnly, ReadWrite] {
                        assert!(!policy.covers(&marker, access), "{policy:?}");
                        assert_eq!(
                            policy.covers(&memory.join("notes"), access),
                            private == child
                        );
                    }
                    assert!(policy.authorize_read(marker.to_str().unwrap()).is_err());
                    assert_eq!(policy.memory.as_ref(), (private == child).then_some(memory));
                    let ops = policy.operations();
                    assert!(!ops.iter().any(|op| matches!(op,
                        FilesystemOperation::Expose { path, .. } | FilesystemOperation::Protect(path)
                            if path.starts_with(private))), "{ops:?}");
                    fs::remove_file(&link).unwrap();
                }
            }
        }
    }

    /// No shell reaches a private directory, the Main's or a member's,
    /// whatever the grants: a grant on it or inside it is dropped, and it is
    /// masked even with none. While it is missing nothing is masked, and a
    /// grant on it is still dropped.
    #[test]
    fn private_directories_are_reached_by_no_grant() {
        for name in PRIVATE_DIRS {
            is_reached_by_no_grant(name);
        }
    }

    #[test]
    fn distinct_case_sensitive_sibling_can_be_granted() {
        let layout = ClaiLayout::new();
        let private = layout.app.join(RUN_DIR);
        let sibling = layout.app.join("Run");
        fs::create_dir(&private).unwrap();
        match fs::create_dir(&sibling) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                eprintln!("skipped: test volume does not support distinct run and Run directories");
                return;
            }
            Err(error) => panic!("could not create case-sensitive sibling: {error}"),
        }
        let marker = sibling.join("note");
        fs::write(&marker, "sibling").unwrap();
        let policy = layout.compile(&[grant(&sibling, SandboxPathAccess::ReadOnly)]);
        assert_eq!(
            policy.authorize_read(marker.to_str().unwrap()).unwrap(),
            marker
        );
        assert!(policy.hidden.contains(&private));
        assert!(!policy.hidden.contains(&sibling));
    }

    fn is_reached_by_no_grant(name: &str) {
        use FilesystemPathAccess::{ReadOnly, ReadWrite};
        use SandboxPathAccess as Access;
        let layout = ClaiLayout::new();
        let ClaiLayout {
            home,
            app,
            workspace,
            ..
        } = &layout;
        let private = app.join(name);
        let file = private.join("file");
        let own = app.join("agents/me/craft");
        fs::create_dir_all(&own).unwrap();
        for exists in [false, true] {
            if exists {
                fs::create_dir(&private).unwrap();
                fs::write(&file, "{}").unwrap();
            }
            for grants in [
                vec![],
                vec![grant(home, Access::ReadOnly)],
                vec![grant(home, Access::ReadWrite)],
                vec![grant(app, Access::ReadOnly)],
                vec![grant(app, Access::ReadWrite)],
                vec![grant(&private, Access::ReadOnly)],
                vec![
                    grant(home, Access::ReadOnly),
                    grant(&private, Access::ReadWrite),
                    grant(&file, Access::ReadWrite),
                ],
            ] {
                let member = EffectiveFilesystemPolicy::compile_with(
                    workspace,
                    &grants,
                    Some(home),
                    Some(app),
                    Some(&own),
                )
                .unwrap();
                for policy in [&layout.compile(&grants), &member] {
                    for path in [&private, &file] {
                        for access in [ReadOnly, ReadWrite] {
                            assert!(!policy.covers(path, access), "{grants:?}");
                        }
                        assert!(policy.is_private(path));
                    }
                    assert!(policy
                        .path_grants
                        .iter()
                        .all(|g| !g.host_path.starts_with(&private)));
                    assert_eq!(policy.hidden.contains(&private), exists, "{grants:?}");
                    let ops = policy.operations();
                    let mask = ops
                        .iter()
                        .position(|op| matches!(op, FilesystemOperation::Mask(p) if *p == private));
                    assert_eq!(mask.is_some(), exists, "{ops:?}");
                    assert!(
                        !ops.iter().any(|op| matches!(op,
                            FilesystemOperation::Expose { path, .. }
                            | FilesystemOperation::Protect(path)
                            if path.starts_with(&private))),
                        "{ops:?}"
                    );
                }
            }
        }
    }

    /// No policy is compiled while the app directory cannot be resolved; one
    /// that does not exist yet is no error.
    #[cfg(unix)]
    #[test]
    fn an_unresolvable_app_directory_is_an_error_but_a_missing_one_is_not() {
        use std::os::unix::fs::PermissionsExt;
        let temp = crate::fs_removal::ForcedTempDir::new();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join("ws");
        let parent = base.join("parent");
        let app = parent.join(".clai");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&parent).unwrap();
        let compile =
            |app: &Path| EffectiveFilesystemPolicy::compile_in(&workspace, &[], None, Some(app));

        compile(&app).expect("missing");
        compile(&app.join("")).expect("missing, with a trailing slash");
        fs::create_dir(&app).unwrap();
        compile(&app).expect("existing");
        std::os::unix::fs::symlink(base.join("missing"), base.join("link")).unwrap();
        for dangling in ["link", "link/"] {
            compile(&base.join(dangling)).expect_err(dangling);
        }
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::symlink_metadata(&app).is_ok() {
            eprintln!("skipped: permissions do not restrict this user");
            return;
        }
        assert_unresolved(compile(&app), &app);
    }

    /// The policy does not depend on how the app directory is spelled: a
    /// relative path protects the same, and is an error as well when it cannot
    /// be resolved or holds a dangling link.
    #[cfg(unix)]
    #[test]
    fn a_relative_app_directory_protects_like_an_absolute_one() {
        let workspace = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().canonicalize().unwrap();
        for name in ["agents", "credentials", "run"] {
            fs::create_dir(app.join(name)).unwrap();
        }
        let relative = from_current_dir(&app);
        let compile = |app: &Path| {
            let grants = [grant(temp.path(), SandboxPathAccess::ReadWrite)];
            EffectiveFilesystemPolicy::compile_in(workspace.path(), &grants, None, Some(app))
        };
        let link = app.join("skills");
        std::os::unix::fs::symlink(app.join("missing"), &link).unwrap();
        assert_unresolved(compile(&relative), &link);
        fs::remove_file(&link).unwrap();
        let policy = compile(&relative).unwrap();
        assert_eq!(policy.hidden.len(), 3, "{policy:?}");
        assert_eq!(
            format!("{policy:?}"),
            format!("{:?}", compile(&app).unwrap())
        );

        // Tests run in the package directory: nothing can be looked up below
        // the file `Cargo.toml` there.
        let unresolvable = Path::new("Cargo.toml/.clai");
        assert_unresolved(compile(unresolvable), unresolvable);
    }

    /// No policy is compiled while an entry of the app directory, or where a
    /// symlink directly inside it leads, cannot be looked up.
    #[cfg(unix)]
    #[test]
    fn an_app_directory_entry_that_cannot_be_looked_up_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let temp = crate::fs_removal::ForcedTempDir::new();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join("ws");
        let app = base.join(".clai");
        let locked = base.join("locked");
        for dir in [&workspace, &app, &locked] {
            fs::create_dir(dir).unwrap();
        }
        let set_mode =
            |dir: &Path, mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        let compile = || EffectiveFilesystemPolicy::compile_in(&workspace, &[], None, Some(&app));

        set_mode(&locked, 0o000);
        // Neither target exists, so a user whom modes do not restrict gets an
        // error too.
        for target in [base.join("missing"), locked.join("target")] {
            for name in ["agents", "credentials", "run", "skills"] {
                let link = app.join(name);
                std::os::unix::fs::symlink(&target, &link).unwrap();
                assert_unresolved(compile(), &link);
                fs::remove_file(&link).unwrap();
            }
        }
        let skills = app.join("skills");
        fs::create_dir(&skills).unwrap();
        std::os::unix::fs::symlink(base.join("missing"), skills.join("x")).unwrap();
        compile().expect("only links directly inside the app directory count");

        if fs::read_dir(&locked).is_ok() {
            eprintln!("skipped: permissions do not restrict this user");
            return;
        }
        // Its entries can be listed but not inspected, then the reverse.
        set_mode(&app, 0o600);
        assert_unresolved(compile(), &app.join("agents"));
        link_targets(&app).expect_err("whether `skills` is a symlink is unknown");
        set_mode(&app, 0o300);
        assert_unresolved(compile(), &app);
    }

    /// The error is about `path` itself, not about something inside it.
    #[cfg(unix)]
    fn assert_unresolved(policy: Result<EffectiveFilesystemPolicy, String>, path: &Path) {
        let error = policy.unwrap_err();
        assert!(
            error.starts_with(&format!("Path {} ", path.display())),
            "{error}"
        );
    }

    /// When the agents directory is a symlink, its target is what is hidden,
    /// and no read-only bind of CLAI's state exposes it again.
    #[cfg(unix)]
    #[test]
    fn craft_stays_hidden_behind_a_symlinked_agents_directory() {
        use SandboxPathAccess as Access;
        let layout = ClaiLayout::new();
        let data = layout.base.join("data");
        let agents = data.join("agents");
        let own = agents.join("me/craft");
        let other = agents.join("other/craft");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&other).unwrap();
        let link = layout.app.join("agents");
        std::os::unix::fs::symlink(&agents, &link).unwrap();

        for grants in [
            vec![grant(&data, Access::ReadWrite)],
            vec![
                grant(&layout.home, Access::ReadWrite),
                grant(&data, Access::ReadWrite),
                grant(&link.join("other"), Access::ReadWrite),
            ],
        ] {
            for craft in [None, Some(link.join("me/craft"))] {
                let policy = EffectiveFilesystemPolicy::compile_with(
                    &layout.workspace,
                    &grants,
                    Some(&layout.home),
                    Some(&layout.app),
                    craft.as_deref(),
                )
                .unwrap();
                assert_eq!(policy.hidden, vec![agents.clone()]);
                assert!(policy.is_agents_craft(&other));
                assert!(!policy.covers(&other.join("x.md"), FilesystemPathAccess::ReadOnly));
                let ops = policy.operations();
                let mask = ops
                    .iter()
                    .position(|op| matches!(op, FilesystemOperation::Mask(p) if *p == agents));
                assert!(mask.is_some(), "{ops:?}");
                for (at, op) in ops.iter().enumerate() {
                    if let FilesystemOperation::Expose { path, .. }
                    | FilesystemOperation::Protect(path) = op
                    {
                        if path.starts_with(&agents) {
                            assert!(
                                craft.is_some() && *path == own && Some(at) > mask,
                                "{ops:?}"
                            );
                        }
                    }
                }
                assert_eq!(policy.memory.as_ref() == Some(&own), craft.is_some());
            }
        }
    }

    /// A craft directory that is a symlink, that another member's folder
    /// holds, or that lies outside the agents directory, is never exposed.
    #[cfg(unix)]
    #[test]
    fn craft_must_be_a_real_directory_under_agents() {
        let layout = ClaiLayout::new();
        let agents = layout.app.join("agents");
        let outside = layout.base.join("outside");
        fs::create_dir_all(agents.join("me")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, agents.join("me/craft")).unwrap();
        let other = agents.join("other/craft");
        fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink("other", agents.join("linked")).unwrap();
        for dir in [
            agents.join("me/craft"),
            agents.join("linked/craft"),
            outside.clone(),
            agents.clone(),
        ] {
            let policy = EffectiveFilesystemPolicy::compile_with(
                &layout.workspace,
                &[],
                Some(&layout.home),
                Some(&layout.app),
                Some(&dir),
            )
            .unwrap();
            assert_eq!(policy.memory, None, "{dir:?}");
            assert_eq!(policy.hidden, std::slice::from_ref(&agents), "{dir:?}");
            for path in [&outside, &other] {
                assert!(!policy.covers(path, FilesystemPathAccess::ReadOnly));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn memory_stays_out_of_reach_when_its_clai_leads_outside_every_write_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join("ws");
        let state = base.join("elsewhere");
        fs::create_dir_all(state.join("memory")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(&state, workspace.join(".clai")).unwrap();

        let policy = EffectiveFilesystemPolicy::compile_in(&workspace, &[], None, None).unwrap();
        assert!(policy.read_only_state.is_empty());
        assert_eq!(policy.memory, None);
    }

    #[test]
    fn cwd_allows_read_grants_and_missing_descendants_but_rejects_escape() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let read = root.join("read");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&read).unwrap();
        let policy = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[grant(&read, SandboxPathAccess::ReadOnly)],
            None,
        )
        .unwrap();
        assert_eq!(policy.authorize_read(".").unwrap(), workspace);
        assert_eq!(
            policy.authorize_read("new/child").unwrap(),
            workspace.join("new/child")
        );
        assert_eq!(policy.authorize_read(read.to_str().unwrap()).unwrap(), read);
        assert!(policy.authorize_read("../outside").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn configured_symlink_grants_resolve_before_folding_and_cwd_checks() {
        use FilesystemPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("ws");
        let outside = root.join("outside");
        fs::create_dir_all(workspace.join("docs")).unwrap();
        fs::create_dir_all(outside.join("sub")).unwrap();
        let escape = workspace.join("escape");
        let inside = root.join("inside");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        std::os::unix::fs::symlink(workspace.join("docs"), &inside).unwrap();
        let ungranted = EffectiveFilesystemPolicy::compile(&workspace, &[], None).unwrap();
        assert!(ungranted.authorize_read("escape").is_err());
        let policy = EffectiveFilesystemPolicy::from_config(
            &workspace,
            &[
                FilesystemPathGrant {
                    path: escape.display().to_string(),
                    access: ReadOnly,
                    origin: None,
                },
                FilesystemPathGrant {
                    path: inside.display().to_string(),
                    access: ReadOnly,
                    origin: None,
                },
            ],
            None,
            &root.join("profile"),
            None,
        )
        .unwrap();
        assert_eq!(
            policy.path_grants,
            vec![grant(&outside, SandboxPathAccess::ReadOnly)]
        );
        assert_eq!(
            policy.authorize_read("escape/sub").unwrap(),
            outside.join("sub")
        );
        assert_eq!(
            policy.authorize_read(inside.to_str().unwrap()).unwrap(),
            workspace.join("docs")
        );
        assert!(!policy.covers(&outside, ReadWrite));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_workspace_uses_configured_container_and_resolved_target() {
        use SandboxPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let container = home.join(".clai/workspaces");
        let target = home.join("projects/ws");
        let notes = home.join("projects/notes");
        let sibling = container.join("other");
        for path in [&container, &target.join("docs"), &notes, &sibling] {
            fs::create_dir_all(path).unwrap();
        }
        let workspace = container.join("own");
        std::os::unix::fs::symlink(&target, &workspace).unwrap();
        std::os::unix::fs::symlink(&sibling, target.join("escape")).unwrap();
        let policy = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[
                grant(&home, ReadWrite),
                grant(&notes, ReadOnly),
                grant(&target.join("docs"), ReadOnly),
            ],
            Some(&home),
        )
        .unwrap();
        assert_eq!(policy.workspace_root, target);
        assert_eq!(policy.mask, Some(container));
        assert_eq!(policy.path_grants, vec![grant(&home, ReadWrite)]);
        assert_eq!(policy.authorize_read(".").unwrap(), target);
        assert!(policy.authorize_read("escape").is_err());
        assert_eq!(
            policy.authorize_read(notes.to_str().unwrap()).unwrap(),
            notes
        );
        assert!(!policy.covers(&sibling, FilesystemPathAccess::ReadOnly));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_container_resolves_mask_grants_and_workspace_together() {
        use SandboxPathAccess::{ReadOnly, ReadWrite};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let real = home.join("state/clai/workspaces");
        let sibling = real.join("other");
        fs::create_dir_all(real.join("own/docs")).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        std::os::unix::fs::symlink(home.join("state/clai"), home.join(".clai")).unwrap();
        let alias = home.join("shortcut");
        std::os::unix::fs::symlink(&sibling, &alias).unwrap();
        let workspace = home.join(".clai/workspaces/own");
        let policy = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[
                grant(&home, ReadWrite),
                grant(&real.join("own/docs"), ReadOnly),
            ],
            Some(&home),
        )
        .unwrap();
        assert_eq!(policy.mask, Some(real.clone()));
        assert_eq!(policy.path_grants, vec![grant(&home, ReadWrite)]);
        assert!(!policy.covers(&sibling, FilesystemPathAccess::ReadOnly));
        assert!(policy.covers(&real.join("own/docs"), FilesystemPathAccess::ReadWrite));
        let explicit = EffectiveFilesystemPolicy::compile(
            &workspace,
            &[grant(&home, ReadWrite), grant(&alias, ReadOnly)],
            Some(&home),
        )
        .unwrap();
        assert!(explicit.path_grants.contains(&grant(&sibling, ReadOnly)));
        assert_eq!(
            explicit.authorize_read(alias.to_str().unwrap()).unwrap(),
            sibling
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_optional_grant_is_omitted_but_workspace_and_cwd_remain_strict() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let link = root.join("dangling");
        std::os::unix::fs::symlink(root.join("missing"), &link).unwrap();
        let grant = SandboxPathGrant {
            host_path: link.clone(),
            access: SandboxPathAccess::ReadWrite,
        };
        let policy = EffectiveFilesystemPolicy::compile(&workspace, &[grant], None).unwrap();
        assert!(policy.path_grants.is_empty());
        assert_eq!(policy.authorize_read(".").unwrap(), workspace);
        assert!(policy.authorize_read(link.to_str().unwrap()).is_err());
        assert!(!policy.covers(&link, FilesystemPathAccess::ReadWrite));
        assert!(EffectiveFilesystemPolicy::compile(&link, &[], None).is_err());
    }
}
