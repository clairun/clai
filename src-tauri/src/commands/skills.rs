//! Skill catalog commands.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::bundled;
use crate::config::{
    discover_skills, discover_skills_with_diagnostics, SkillDefinition, SkillSourceConfig,
    SkillSourceDiagnostic, SkillSourceKind,
};
use crate::core::methods::Core;
use crate::windows_console::HideConsoleWindow;
use crate::AppState;

const GIT_SYNC_TIMEOUT: Duration = Duration::from_secs(120);
const GIT_SYNC_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Removes every skill reference that belongs to the given source, from the
/// shared agent library as well as from each workspace's Main.
///
/// Both stores have to be swept: a shared teammate that keeps a reference to a
/// deleted source would carry the dangling skill into every workspace that
/// assigned it.
fn sweep_workspace_agent_skill_ids(state: &AppState, source_id: &str) -> Result<(), String> {
    let prefix = format!("{}:", source_id);
    let app_config = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .get();
    let locators = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locators_sorted();
    for locator in locators {
        // Atomic RMW + index refresh (see `AppState::update_workspace_config_at`);
        // unchanged configs are rewritten with identical content, which the
        // atomic save makes harmless — sweeps only run on rare rename/delete
        // actions.
        state.update_workspace_config_at(&locator.root_path, |config| {
            let mut changed = false;
            let now = chrono::Utc::now().timestamp_millis();
            if let Some(agent) = config.main_agent.as_mut() {
                changed = drop_skills_with_prefix(&app_config, agent, &prefix, now);
            }
            if changed {
                config.updated_at = now;
            }
            Ok(())
        })?;
    }

    let manager = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    manager
        .update(|config| {
            let now = chrono::Utc::now().timestamp_millis();
            let snapshot = config.clone();
            for definition in &mut config.agent_definitions {
                if drop_skills_with_prefix(&snapshot, &mut definition.behavior, &prefix, now) {
                    definition.revision += 1;
                }
            }
        })
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Rewrites one agent's skill selection without the source's skills. Returns
/// whether anything was removed.
fn drop_skills_with_prefix(
    app_config: &crate::config::AppConfig,
    agent: &mut crate::config::WorkspaceAgent,
    prefix: &str,
    now: i64,
) -> bool {
    let ids =
        crate::config::workspace_config::refs_to_skill_ids(app_config, &agent.selected_skills);
    if !ids.iter().any(|skill_id| skill_id.starts_with(prefix)) {
        return false;
    }
    let filtered: Vec<String> = ids
        .into_iter()
        .filter(|skill_id| !skill_id.starts_with(prefix))
        .collect();
    agent.selected_skills =
        crate::config::workspace_config::skill_ids_to_refs(app_config, &filtered);
    agent.touch(now);
    true
}

#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AddSkillSourceRequest {
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub reference: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetSkillSourceEnabledRequest {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SkillSourceResponse {
    #[serde(flatten)]
    #[ts(flatten)]
    pub source: SkillSourceConfig,
    pub managed_kind: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SkillCatalogResponse {
    pub sources: Vec<SkillSourceResponse>,
    pub skills: Vec<SkillDefinition>,
    pub diagnostics: Vec<SkillSourceDiagnostic>,
}

impl From<SkillSourceConfig> for SkillSourceResponse {
    fn from(source: SkillSourceConfig) -> Self {
        let managed_kind = if bundled::is_bundled_source(&source) {
            Some("bundled".to_string())
        } else {
            None
        };
        Self {
            source,
            managed_kind,
            read_only: true,
        }
    }
}

/// The parameters of a method that works on one skill source.
#[derive(Deserialize)]
pub struct OneSource {
    id: String,
}

pub fn list(core: Core) -> Result<Vec<SkillDefinition>, String> {
    let config = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager.get()
    };

    Ok(discover_skills(&config))
}

pub fn catalog(core: Core) -> Result<SkillCatalogResponse, String> {
    let config = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager.get()
    };

    let (skills, diagnostics) = discover_skills_with_diagnostics(&config);
    Ok(SkillCatalogResponse {
        sources: config
            .skill_sources
            .into_iter()
            .map(SkillSourceResponse::from)
            .collect(),
        skills,
        diagnostics,
    })
}

pub async fn add_source(
    core: Core,
    request: AddSkillSourceRequest,
) -> Result<SkillSourceConfig, String> {
    let name = request.name.trim();
    if name.is_empty() {
        return Err("Skill source name is required.".to_string());
    }

    let kind = request
        .kind
        .as_deref()
        .unwrap_or("local")
        .trim()
        .to_ascii_lowercase();
    let mut source = match kind.as_str() {
        "local" => {
            let path = request.path.as_deref().unwrap_or("").trim();
            if path.is_empty() {
                return Err("Skill source path is required.".to_string());
            }
            SkillSourceConfig::new_local(name.to_string(), path.to_string())
        }
        "git" => {
            let uri = request.uri.as_deref().unwrap_or("").trim();
            if uri.is_empty() {
                return Err("Git skill source URI is required.".to_string());
            }
            let reference = request
                .reference
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let mut source =
                SkillSourceConfig::new_git(name.to_string(), uri.to_string(), reference, None);
            let local_path = skill_source_cache_root().join(&source.id);
            if let SkillSourceKind::Git {
                local_path: slot, ..
            } = &mut source.source
            {
                *slot = Some(local_path.display().to_string());
            }
            sync_git_skill_source_blocking(source, true).await?
        }
        other => {
            return Err(format!(
                "Unsupported skill source kind '{}'. Expected 'local' or 'git'.",
                other
            ));
        }
    };
    source.updated_at = chrono::Utc::now().to_rfc3339();

    let config_manager = core
        .state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    config_manager
        .add_skill_source(source.clone())
        .map_err(|e| format!("Failed to add skill source: {}", e))?;

    Ok(source)
}

pub async fn refresh_source(core: Core, params: OneSource) -> Result<SkillSourceConfig, String> {
    let OneSource { id } = params;
    let mut source = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager
            .get_skill_sources()
            .into_iter()
            .find(|source| source.id == id)
            .ok_or_else(|| format!("Skill source not found: {}", id))?
    };

    if matches!(source.source, SkillSourceKind::Git { .. }) {
        source = sync_git_skill_source_blocking(source, false).await?;
    }
    source.updated_at = chrono::Utc::now().to_rfc3339();

    let config_manager = core
        .state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    config_manager
        .update(|config| {
            if let Some(existing) = config
                .skill_sources
                .iter_mut()
                .find(|existing| existing.id == source.id)
            {
                *existing = source.clone();
            }
        })
        .map_err(|e| format!("Failed to update skill source: {}", e))?;

    Ok(source)
}

pub fn set_source_enabled(
    core: Core,
    request: SetSkillSourceEnabledRequest,
) -> Result<SkillSourceConfig, String> {
    let mut updated = None;
    let config_manager = core
        .state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    config_manager
        .update(|config| {
            if let Some(source) = config
                .skill_sources
                .iter_mut()
                .find(|source| source.id == request.id)
            {
                source.enabled = request.enabled;
                source.updated_at = chrono::Utc::now().to_rfc3339();
                updated = Some(source.clone());
            }
        })
        .map_err(|e| format!("Failed to update skill source: {}", e))?;

    updated.ok_or_else(|| format!("Skill source not found: {}", request.id))
}

pub fn delete_source(core: Core, params: OneSource) -> Result<(), String> {
    let OneSource { id } = params;
    let source = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager
            .get_skill_sources()
            .into_iter()
            .find(|source| source.id == id)
    };

    if let Some(source) = &source {
        if bundled::is_bundled_source(source) {
            return Err(
                "The default CLAI skills source is app-managed and cannot be deleted.".to_string(),
            );
        }
    }

    // Sweep while the source is still present in AppConfig so stable skill refs
    // can be resolved back to the frontend `sourceId:slug` form.
    sweep_workspace_agent_skill_ids(&core.state, &id)?;

    let removed = {
        let config_manager = core
            .state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager
            .remove_skill_source(&id)
            .map_err(|e| format!("Failed to delete skill source: {}", e))?
    };

    if removed {
        if let Some(source) = source {
            let _ = remove_git_cache_if_owned(&source);
        }
        Ok(())
    } else {
        Err(format!("Skill source not found: {}", id))
    }
}

fn skill_source_cache_root() -> PathBuf {
    crate::paths::clai_cache_skill_sources_root()
}

pub async fn sync_default_skill_source(state: &AppState) -> Result<(), String> {
    let source = {
        let config_manager = state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager
            .get_skill_sources()
            .into_iter()
            .find(bundled::is_bundled_source)
    };

    let Some(mut source) = source else {
        return Ok(());
    };
    if !source.enabled {
        return Ok(());
    }
    if !matches!(source.source, SkillSourceKind::Git { .. }) {
        return Ok(());
    }

    source = sync_git_skill_source_blocking(source, false).await?;
    source.updated_at = chrono::Utc::now().to_rfc3339();

    let config_manager = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    config_manager
        .update(|config| {
            if let Some(existing) = config
                .skill_sources
                .iter_mut()
                .find(|existing| existing.id == source.id)
            {
                *existing = source.clone();
            }
        })
        .map_err(|e| format!("Failed to update default skill source: {}", e))
}

async fn sync_git_skill_source_blocking(
    mut source: SkillSourceConfig,
    cleanup_on_error: bool,
) -> Result<SkillSourceConfig, String> {
    let source_for_cleanup = source.clone();
    tokio::task::spawn_blocking(move || {
        sync_git_skill_source(&mut source)?;
        Ok(source)
    })
    .await
    .map_err(|error| format!("Git skill source task failed: {}", error))?
    .inspect_err(|_| {
        if cleanup_on_error {
            let _ = remove_git_cache_if_owned(&source_for_cleanup);
        }
    })
}

fn sync_git_skill_source(source: &mut SkillSourceConfig) -> Result<(), String> {
    let SkillSourceKind::Git {
        uri,
        reference,
        local_path,
    } = &mut source.source
    else {
        return Ok(());
    };

    let root = skill_source_cache_root();
    let path = local_path
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(&source.id));
    if local_path.is_none() {
        *local_path = Some(path.display().to_string());
    }

    if !path.starts_with(&root) {
        return Err("Git skill source cache path is outside the CLAI data directory.".to_string());
    }

    if path.join(".git").exists() {
        run_git(Some(&path), ["fetch", "--all", "--tags", "--prune"])?;
        if let Some(reference) = reference
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            run_git(Some(&path), ["checkout", "--force", reference])?;
            let _ = run_git(Some(&path), ["pull", "--ff-only"]);
        } else {
            run_git(Some(&path), ["pull", "--ff-only"])?;
        }
        return Ok(());
    }

    if path.exists()
        && fs::read_dir(&path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "Git skill source cache path already exists and is not empty: {}",
            path.display()
        ));
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create skill source cache: {}", error))?;
    }

    run_git(
        None,
        [OsStr::new("clone"), OsStr::new(uri), path.as_os_str()],
    )?;
    if let Some(reference) = reference
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        run_git(Some(&path), ["checkout", "--force", reference])?;
    }
    Ok(())
}

/// Builds the `git` command, wrapping it with `flatpak-spawn --host` when
/// running inside a Flatpak sandbox. The sandbox image ships no `git` on its
/// PATH, so a bare `Command::new("git")` fails with `os error 2` (No such
/// file or directory) — the symptom users hit when adding a git skill source.
/// On the host `git` is available, so we hop out via `flatpak-spawn --host`,
/// mirroring how editor/terminal launches are spawned (see
/// `system_apps::spawn_host_detached`).
///
/// The working directory needs care across the Flatpak hop. Outside Flatpak we
/// set `current_dir` directly on `git`. Inside Flatpak we must pass it as
/// `flatpak-spawn --directory=<dir>`: setting `current_dir` on the
/// `flatpak-spawn` wrapper only moves the wrapper itself, not the host `git` it
/// spawns, so `git fetch`/`checkout`/`pull` would otherwise run in the wrong
/// directory and fail to find `.git/`. The skill-source cache lives under the
/// user's real home (`~/.clai/cache/skill-sources/...`), which Flatpak maps at
/// the same path inside the sandbox (`--filesystem=home`), so the directory
/// resolves to the same location on both sides of the hop.
fn build_git_command(in_flatpak: bool, current_dir: Option<&Path>) -> Command {
    let mut command = if in_flatpak {
        let mut command = Command::new("flatpak-spawn");
        if let Some(current_dir) = current_dir {
            command.arg(format!("--directory={}", current_dir.display()));
        }
        command
            .arg("--env=GIT_TERMINAL_PROMPT=0")
            .arg("--env=GIT_ASKPASS=true")
            .arg("--host")
            .arg("git");
        command
    } else {
        let mut command = Command::new("git");
        if let Some(current_dir) = current_dir {
            command.current_dir(current_dir);
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "true");
        command
    };
    // Background git must not flash a console window on Windows. Applied
    // after the branch (a no-op for the Linux-only flatpak arm) so a future
    // refactor cannot drop it from one arm.
    command.hide_console_window();
    command
}

fn run_git<I, S>(current_dir: Option<&Path>, args: I) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = build_git_command(crate::providers::is_flatpak(), current_dir);
    command.args(args);

    let output = run_git_command_with_timeout(command, GIT_SYNC_TIMEOUT)?;
    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let message = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("git exited with status {}", output.status)
    };
    Err(message)
}

fn run_git_command_with_timeout(mut command: Command, timeout: Duration) -> Result<Output, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("Failed to execute git: {}", error))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture git stdout".to_string())?;
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });

    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture git stderr".to_string())?;
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).map(|_| buf)
    });

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("Failed to wait for git: {}", error))?
        {
            let stdout = stdout_reader
                .join()
                .map_err(|_| "Failed to join git stdout reader".to_string())?
                .map_err(|error| format!("Failed to read git stdout: {}", error))?;
            let stderr = stderr_reader
                .join()
                .map_err(|_| "Failed to join git stderr reader".to_string())?
                .map_err(|error| format!("Failed to read git stderr: {}", error))?;
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(format!("git timed out after {} seconds", timeout.as_secs()));
        }

        thread::sleep(GIT_SYNC_POLL_INTERVAL);
    }
}

fn remove_git_cache_if_owned(source: &SkillSourceConfig) -> Result<(), String> {
    let SkillSourceKind::Git {
        local_path: Some(local_path),
        ..
    } = &source.source
    else {
        return Ok(());
    };

    let root = skill_source_cache_root();
    let path = PathBuf::from(local_path);
    if path.starts_with(&root) && path.exists() {
        fs::remove_dir_all(&path)
            .map_err(|error| format!("Failed to remove skill source cache: {}", error))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::commands::path_grants::approval_destination_tests::{Fixture, WORKSPACE_ID};
    use crate::config::workspace_config::skill_ids_to_refs;
    use crate::core::methods::tests::call;

    fn command_env_value<'a>(command: &'a Command, key: &str) -> Option<&'a OsStr> {
        command
            .get_envs()
            .find_map(|(name, value)| (name == OsStr::new(key)).then_some(value).flatten())
    }

    #[test]
    fn build_git_command_native_invokes_git_directly() {
        let command = build_git_command(false, None);
        assert_eq!(command.get_program(), OsStr::new("git"));
        assert_eq!(command.get_args().count(), 0);
        assert_eq!(command.get_current_dir(), None);
        assert_eq!(
            command_env_value(&command, "GIT_TERMINAL_PROMPT"),
            Some(OsStr::new("0"))
        );
        assert_eq!(
            command_env_value(&command, "GIT_ASKPASS"),
            Some(OsStr::new("true"))
        );
    }

    #[test]
    fn build_git_command_native_applies_cwd_directly() {
        let dir = Path::new("/tmp/clai-skill-cache");
        let command = build_git_command(false, Some(dir));
        assert_eq!(command.get_program(), OsStr::new("git"));
        assert_eq!(command.get_current_dir(), Some(dir));
        // Native path must NOT add a flatpak-spawn --directory flag.
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn build_git_command_in_flatpak_wraps_with_flatpak_spawn() {
        let command = build_git_command(true, None);
        assert_eq!(command.get_program(), OsStr::new("flatpak-spawn"));
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("--env=GIT_TERMINAL_PROMPT=0"),
                OsStr::new("--env=GIT_ASKPASS=true"),
                OsStr::new("--host"),
                OsStr::new("git")
            ]
        );
        // No cwd requested -> no --directory and no wrapper cwd.
        assert_eq!(command.get_current_dir(), None);
    }

    #[test]
    fn build_git_command_in_flatpak_forwards_cwd_via_directory_flag() {
        let dir = Path::new("/home/user/.clai/cache/skill-sources/abc");
        let command = build_git_command(true, Some(dir));
        assert_eq!(command.get_program(), OsStr::new("flatpak-spawn"));
        let args: Vec<&OsStr> = command.get_args().collect();
        // cwd is passed with --directory=, BEFORE --host git, so the host git
        // (not the flatpak-spawn wrapper) runs in the repo directory.
        assert_eq!(
            args,
            vec![
                OsStr::new("--directory=/home/user/.clai/cache/skill-sources/abc"),
                OsStr::new("--env=GIT_TERMINAL_PROMPT=0"),
                OsStr::new("--env=GIT_ASKPASS=true"),
                OsStr::new("--host"),
                OsStr::new("git"),
            ]
        );
        // The wrapper's own cwd must NOT be set — that would only move
        // flatpak-spawn, not the host git.
        assert_eq!(command.get_current_dir(), None);
    }

    fn core(fixture: &Fixture) -> Core {
        Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        }
    }

    #[tokio::test]
    async fn the_window_manages_a_skill_source_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let folder = fixture._temp.path().join("skills");
        fs::create_dir_all(folder.join("writer")).unwrap();
        fs::write(folder.join("writer/SKILL.md"), "# Writer\n").unwrap();

        let request = json!({ "kind": "local", "name": " Mine ", "path": folder });
        let added = call(&core, "skill_source_add", json!({ "request": request }))
            .await
            .unwrap();
        assert_eq!(added["name"], "Mine");
        assert_eq!(added["source"], json!({ "kind": "local", "path": folder }));
        let id = &added["id"];

        let skills = call(&core, "skills_list", json!({})).await.unwrap();
        assert_eq!(skills.as_array().unwrap().len(), 1);
        assert_eq!(skills[0]["name"], "Writer");
        assert_eq!(skills[0]["sourceId"], *id);

        let catalog = call(&core, "skills_catalog", json!({})).await.unwrap();
        assert_eq!(catalog["skills"], skills);
        assert_eq!(catalog["sources"][0]["id"], *id);
        assert_eq!(catalog["sources"][0]["managedKind"], Value::Null);
        assert_eq!(catalog["diagnostics"][0]["skillCount"], 1);

        let set_enabled = |enabled: bool| {
            let request = json!({ "id": id, "enabled": enabled });
            call(
                &core,
                "skill_source_set_enabled",
                json!({ "request": request }),
            )
        };
        assert_eq!(set_enabled(false).await.unwrap()["enabled"], false);
        assert_eq!(call(&core, "skills_list", json!({})).await, Ok(json!([])));
        assert_eq!(set_enabled(true).await.unwrap()["enabled"], true);
        assert_eq!(call(&core, "skills_list", json!({})).await, Ok(skills));

        let stored = || {
            fixture
                .state
                .config_manager
                .lock()
                .unwrap()
                .get()
                .skill_sources
        };
        fixture
            .state
            .config_manager
            .lock()
            .unwrap()
            .update(|config| config.skill_sources[0].updated_at = "long ago".into())
            .unwrap();
        let refreshed = call(&core, "skill_source_refresh", json!({ "id": id }))
            .await
            .unwrap();
        assert_ne!(refreshed["updatedAt"], "long ago");
        assert_eq!(json!(stored()), json!([refreshed]));

        assert_eq!(
            call(&core, "skill_source_delete", json!({ "id": id })).await,
            Ok(Value::Null)
        );
        assert!(stored().is_empty());
    }

    /// The source is a repository that was never cloned: there is no cache
    /// folder to delete, and its skills are found by the repository's address.
    #[tokio::test]
    async fn deleting_a_skill_source_takes_its_skills_from_every_agent() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let uri = "https://example.test/skills".to_string();
        let source = SkillSourceConfig::new_git("Team".into(), uri, None, None);
        let id = source.id.clone();
        {
            let manager = fixture.state.config_manager.lock().unwrap();
            manager.add_skill_source(source).unwrap();
            let refs = skill_ids_to_refs(&manager.get(), &[format!("{id}:writer")]);
            manager
                .update(|config| {
                    config.agent_definitions[0].behavior.selected_skills = refs.clone();
                })
                .unwrap();
            fixture
                .state
                .update_workspace_config(WORKSPACE_ID, |config| {
                    config.main_agent.as_mut().unwrap().selected_skills = refs;
                    Ok(())
                })
                .unwrap();
        }

        let deleted = call(&core, "skill_source_delete", json!({ "id": id })).await;

        assert_eq!(deleted, Ok(Value::Null));
        let main = fixture.config().main_agent.unwrap();
        assert!(main.selected_skills.is_empty());
        assert!(fixture.definition().behavior.selected_skills.is_empty());
    }

    #[tokio::test]
    async fn skill_methods_refuse_a_source_they_cannot_use() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let uri = "https://github.com/clairun/clai-skills".to_string();
        let default = SkillSourceConfig::new_git("CLAI".into(), uri, None, None);
        fixture
            .state
            .config_manager
            .lock()
            .unwrap()
            .add_skill_source(default.clone())
            .unwrap();

        let add = |request: Value| ("skill_source_add", json!({ "request": request }));
        for ((method, params), error) in [
            (
                add(json!({ "name": " ", "path": "/skills" })),
                "Skill source name is required.",
            ),
            (
                add(json!({ "name": "Mine" })),
                "Skill source path is required.",
            ),
            (
                add(json!({ "name": "Mine", "kind": "git", "uri": " " })),
                "Git skill source URI is required.",
            ),
            (
                add(json!({ "name": "Mine", "kind": "ftp" })),
                "Unsupported skill source kind 'ftp'. Expected 'local' or 'git'.",
            ),
            (
                ("skill_source_refresh", json!({ "id": "gone" })),
                "Skill source not found: gone",
            ),
            (
                (
                    "skill_source_set_enabled",
                    json!({ "request": { "id": "gone", "enabled": true } }),
                ),
                "Skill source not found: gone",
            ),
            (
                ("skill_source_delete", json!({ "id": "gone" })),
                "Skill source not found: gone",
            ),
            (
                ("skill_source_delete", json!({ "id": default.id })),
                "The default CLAI skills source is app-managed and cannot be deleted.",
            ),
        ] {
            let answer = call(&core, method, params.clone()).await;
            assert_eq!(answer, Err(json!(error)), "{method} {params}");
        }
        let stored = fixture.state.config_manager.lock().unwrap().get();
        assert_eq!(stored.skill_sources, [default]);
    }
}
