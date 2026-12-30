//! Configuration management for CLAI.
//!
//! This module handles loading and saving the application configuration
//! to a JSON file in the platform-specific config directory.

pub mod bundled;
pub mod global_agents;
pub mod types;
pub mod workspace_config;

pub use types::{
    first_enabled_connection, AgentConfig, AiProvider, AppConfig, ClaiConfig,
    ExecutionCapabilityConfig, FilesystemCapabilityConfig, FilesystemPathAccess,
    FilesystemPathGrant, GrantOrigin, McpEnvVar, McpServerAuth, McpServerConfig,
    McpServerTransport, NetworkMode, NetworkPolicy, SandboxSessionBusConfig, ShellAccessMode,
    SkillSourceConfig, SkillSourceKind,
};
pub use workspace_config::{WorkspaceAgent, WorkspaceConfig};

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CONFIG_FILE_NAME: &str = "config.json";

/// Manages loading and saving the application configuration.
pub struct ConfigManager {
    /// Cached configuration (protected by mutex).
    config: Mutex<ClaiConfig>,

    /// Path to the config file.
    config_path: PathBuf,
}

#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SkillDefinition {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source_id: String,
    pub source_name: String,
    pub source_path: String,
    pub content: String,
}

#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SkillSourceDiagnostic {
    pub source_id: String,
    pub source_name: String,
    pub ok: bool,
    pub message: Option<String>,
    pub skill_count: usize,
}

impl SkillDefinition {
    fn prompt_section(&self) -> String {
        format!(
            "### {}\nSource: {}\n\n{}",
            self.name, self.source_path, self.content
        )
    }
}

/// Backfill legacy provider connections in memory after load.
///
/// Before the `protocol_id` / `provider_id` split, a connection stored the
/// wire protocol under `providerId`. serde now routes that legacy key into the
/// brand `provider_id` field, leaving `protocol_id` empty. Backfill it (and
/// default the brand to the protocol when a connection has only a protocol) so
/// existing users keep their providers without recreating them. The file on
/// disk is left as the user wrote it.
fn normalize_provider_connections(config: &mut ClaiConfig) {
    for conn in &mut config.provider_connections {
        if conn.protocol_id.is_empty() {
            conn.protocol_id = conn.provider_id.clone();
        }
        if conn.provider_id.is_empty() {
            conn.provider_id = conn.protocol_id.clone();
        }
    }
}

/// Prepares a freshly loaded config for use and returns whether it must be
/// saved. Only app-managed state (the bundled skill source) triggers a save;
/// user data such as provider connections is only normalized in memory.
fn prepare_loaded_config(config: &mut ClaiConfig) -> bool {
    normalize_provider_connections(config);
    bundled::ensure_bundled_skill_source(config)
}

impl ConfigManager {
    /// Creates a new ConfigManager, loading existing config or creating default.
    ///
    /// If no automations exist in the config, creates the default one.
    pub fn new() -> Result<Self, ConfigError> {
        let config_path = Self::get_config_path();

        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent).map_err(|e| ConfigError::Io {
                operation: "create config directory".to_string(),
                source: e,
            })?;
        }

        let mut config = if config_path.exists() {
            Self::load_from_file(&config_path)?
        } else {
            ClaiConfig::default()
        };

        let needs_save = prepare_loaded_config(&mut config);

        let manager = Self {
            config: Mutex::new(config),
            config_path,
        };

        if needs_save {
            manager.save()?;
        }

        Ok(manager)
    }

    /// Construct a manager around an explicit config.
    ///
    /// This is used by integration tests that need an isolated app config
    /// without reading or writing the user's real CLAI home.
    #[doc(hidden)]
    pub fn new_for_tests(config: ClaiConfig, config_path: PathBuf) -> Self {
        Self {
            config: Mutex::new(config),
            config_path,
        }
    }

    /// Gets the platform-specific config file path.
    fn get_config_path() -> PathBuf {
        crate::paths::clai_home().join(CONFIG_FILE_NAME)
    }

    /// Loads config from a file.
    fn load_from_file(path: &PathBuf) -> Result<ClaiConfig, ConfigError> {
        let contents = fs::read_to_string(path).map_err(|e| ConfigError::Io {
            operation: "read config file".to_string(),
            source: e,
        })?;

        let config: ClaiConfig =
            serde_json::from_str(&contents).map_err(|e| ConfigError::Parse { source: e })?;
        if config.workspace_dirs.len() != 1 {
            return Err(ConfigError::WorkspaceDirs {
                path: path.clone(),
                count: config.workspace_dirs.len(),
            });
        }
        Ok(config)
    }

    /// Saves the current config to disk.
    pub fn save(&self) -> Result<(), ConfigError> {
        let config = self.config.lock().unwrap();
        self.save_to_file(&config)
    }

    /// Saves config to file with atomic write.
    fn save_to_file(&self, config: &ClaiConfig) -> Result<(), ConfigError> {
        let json = serde_json::to_string_pretty(config)
            .map_err(|e| ConfigError::Serialize { source: e })?;

        let temp_path = self.config_path.with_extension("json.tmp");
        let mut file = fs::File::create(&temp_path).map_err(|e| ConfigError::Io {
            operation: "create temp config file".to_string(),
            source: e,
        })?;

        file.write_all(json.as_bytes())
            .map_err(|e| ConfigError::Io {
                operation: "write temp config file".to_string(),
                source: e,
            })?;

        file.sync_all().map_err(|e| ConfigError::Io {
            operation: "sync temp config file".to_string(),
            source: e,
        })?;

        fs::rename(&temp_path, &self.config_path).map_err(|e| ConfigError::Io {
            operation: "rename temp config file".to_string(),
            source: e,
        })?;

        Ok(())
    }

    /// Gets a clone of the current config.
    pub fn get(&self) -> ClaiConfig {
        self.config.lock().unwrap().clone()
    }

    /// Updates the config and saves to disk.
    pub fn update<F>(&self, f: F) -> Result<(), ConfigError>
    where
        F: FnOnce(&mut ClaiConfig),
    {
        let mut config = self.config.lock().unwrap();
        let mut updated = config.clone();
        f(&mut updated);
        self.save_to_file(&updated)?;
        *config = updated;
        Ok(())
    }

    /// Gets all configured MCP servers.
    pub fn get_mcp_servers(&self) -> Vec<McpServerConfig> {
        self.config.lock().unwrap().mcp_servers.clone()
    }

    /// Gets a configured MCP server by ID.
    pub fn get_mcp_server(&self, id: &str) -> Option<McpServerConfig> {
        self.config
            .lock()
            .unwrap()
            .mcp_servers
            .iter()
            .find(|server| server.id == id)
            .cloned()
    }

    /// Adds a new MCP server and saves config.
    pub fn add_mcp_server(&self, server: McpServerConfig) -> Result<(), ConfigError> {
        self.update(|config| {
            config.mcp_servers.push(server);
        })
    }

    /// Updates an existing MCP server and saves config.
    pub fn update_mcp_server<F>(&self, id: &str, updater: F) -> Result<(), ConfigError>
    where
        F: FnOnce(&mut McpServerConfig),
    {
        self.update(|config| {
            if let Some(server) = config.mcp_servers.iter_mut().find(|server| server.id == id) {
                updater(server);
                server.updated_at = chrono::Utc::now().to_rfc3339();
            }
        })
    }

    /// Removes an MCP server.
    ///
    /// Callers must additionally sweep every workspace config's MCP refs
    /// (each agent's `selected_mcp_servers`, disabled refs included) to drop
    /// stale ids — that sweep is
    /// `commands::mcp_servers::sweep_workspace_agent_mcp_ids`.
    pub fn remove_mcp_server(&self, id: &str) -> Result<bool, ConfigError> {
        let mut removed = false;
        self.update(|config| {
            let initial_len = config.mcp_servers.len();
            config.mcp_servers.retain(|server| server.id != id);
            removed = config.mcp_servers.len() != initial_len;
        })?;
        Ok(removed)
    }

    pub fn get_provider_connections(&self) -> Vec<crate::assistant::types::ProviderConnection> {
        self.config.lock().unwrap().provider_connections.clone()
    }

    pub fn get_provider_connection(
        &self,
        id: &str,
    ) -> Option<crate::assistant::types::ProviderConnection> {
        self.config
            .lock()
            .unwrap()
            .provider_connections
            .iter()
            .find(|connection| connection.id == id)
            .cloned()
    }

    pub fn add_provider_connection(
        &self,
        connection: crate::assistant::types::ProviderConnection,
    ) -> Result<(), ConfigError> {
        self.update(|config| {
            config.provider_connections.push(connection);
        })
    }

    pub fn update_provider_connection(
        &self,
        connection: crate::assistant::types::ProviderConnection,
    ) -> Result<(), ConfigError> {
        self.update(|config| {
            if let Some(existing) = config
                .provider_connections
                .iter_mut()
                .find(|existing| existing.id == connection.id)
            {
                *existing = connection;
            }
        })
    }

    pub fn remove_provider_connection(&self, id: &str) -> Result<bool, ConfigError> {
        let mut removed = false;
        self.update(|config| {
            let before = config.provider_connections.len();
            config
                .provider_connections
                .retain(|connection| connection.id != id);
            removed = config.provider_connections.len() != before;
        })?;
        Ok(removed)
    }

    // Agent CRUD helpers removed — agents are workspace-local. Use
    // `commands::workspace_agents::*` instead.

    /// Gets all configured skill sources.
    pub fn get_skill_sources(&self) -> Vec<SkillSourceConfig> {
        self.config.lock().unwrap().skill_sources.clone()
    }

    /// Adds a skill source and saves config.
    pub fn add_skill_source(&self, source: SkillSourceConfig) -> Result<(), ConfigError> {
        self.update(|config| {
            config.skill_sources.push(source);
        })
    }

    /// Removes a skill source.
    ///
    /// Callers must additionally sweep `workspace_agents.selected_skill_ids`
    /// in the DB to drop stale references — that sweep lives in
    /// `commands::skills`.
    pub fn remove_skill_source(&self, id: &str) -> Result<bool, ConfigError> {
        let mut removed = false;
        self.update(|config| {
            let initial_len = config.skill_sources.len();
            config.skill_sources.retain(|source| source.id != id);
            removed = config.skill_sources.len() != initial_len;
        })?;
        Ok(removed)
    }
}

pub fn discover_skills(config: &ClaiConfig) -> Vec<SkillDefinition> {
    discover_skills_with_diagnostics(config).0
}

pub fn discover_skills_with_diagnostics(
    config: &ClaiConfig,
) -> (Vec<SkillDefinition>, Vec<SkillSourceDiagnostic>) {
    let mut skills = Vec::new();
    let mut diagnostics = Vec::new();

    for source in &config.skill_sources {
        if !source.enabled {
            diagnostics.push(SkillSourceDiagnostic {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                ok: true,
                message: Some("Source is disabled.".to_string()),
                skill_count: 0,
            });
            continue;
        }

        let Some(root) = skill_source_local_path(source) else {
            diagnostics.push(SkillSourceDiagnostic {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                ok: false,
                message: Some("Source has no local path yet. Refresh or re-add it.".to_string()),
                skill_count: 0,
            });
            continue;
        };
        if !root.exists() {
            diagnostics.push(SkillSourceDiagnostic {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                ok: false,
                message: Some(format!("Source path does not exist: {}", root.display())),
                skill_count: 0,
            });
            continue;
        }

        let before = skills.len();
        match discover_skill_files(source, &root, &root, &mut skills) {
            Ok(()) => diagnostics.push(SkillSourceDiagnostic {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                ok: true,
                message: None,
                skill_count: skills.len() - before,
            }),
            Err(error) => {
                skills.truncate(before);
                diagnostics.push(SkillSourceDiagnostic {
                    source_id: source.id.clone(),
                    source_name: source.name.clone(),
                    ok: false,
                    message: Some(error),
                    skill_count: 0,
                });
            }
        }
    }

    skills.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    (skills, diagnostics)
}

/// Build the "system prompt seed" for an agent: the user-set description
/// plus content of every selected skill, rendered as a single string.
/// Called when each run starts — see
/// [`crate::assistant::run_context::resolve_run_context`].
pub fn compose_agent_instructions(
    config: &ClaiConfig,
    description: &str,
    selected_skill_ids: &[String],
) -> String {
    let base = description.to_string();
    let skills = discover_skills(config);
    let selected: Vec<_> = selected_skill_ids
        .iter()
        .filter_map(|skill_id| skills.iter().find(|skill| &skill.id == skill_id))
        .collect();

    if selected.is_empty() {
        return base;
    }

    let mut prompt = base;
    prompt.push_str("\n\n## Selected Skills\n");
    prompt.push_str(
        "Identify and follow the skills relevant to your task. \
         Before finishing, verify that you followed them and correct any missed steps. \
         If a skill expects a tool or runtime capability that is unavailable, report that as a runtime blocker.\n",
    );
    for skill in selected {
        prompt.push('\n');
        prompt.push_str(&skill.prompt_section());
        prompt.push('\n');
    }
    prompt
}

fn skill_source_local_path(source: &SkillSourceConfig) -> Option<PathBuf> {
    match &source.source {
        SkillSourceKind::Local { path } => Some(PathBuf::from(path)),
        SkillSourceKind::Git { local_path, .. } => local_path.as_ref().map(PathBuf::from),
    }
}

fn discover_skill_files(
    source: &SkillSourceConfig,
    root: &Path,
    dir: &Path,
    skills: &mut Vec<SkillDefinition>,
) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            return Err(format!(
                "Failed to read skill source directory {}: {}",
                dir.display(),
                error
            ));
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if should_skip_skill_dir(&path) {
                continue;
            }
            discover_skill_files(source, root, &path, skills)?;
            continue;
        }

        if !file_type.is_file()
            || path.file_name().and_then(|name| name.to_str()) != Some("SKILL.md")
        {
            continue;
        }

        let content = fs::read_to_string(&path)
            .map_err(|error| format!("Failed to read {}: {}", path.display(), error))?;
        let relative_path = path
            .strip_prefix(root)
            .unwrap_or(path.as_path())
            .to_string_lossy()
            .replace('\\', "/");
        let skill_dir = Path::new(&relative_path)
            .parent()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "root".to_string());

        skills.push(SkillDefinition {
            id: format!("{}:{}", source.id, skill_dir),
            name: skill_name_from_content(&content).unwrap_or_else(|| skill_dir.clone()),
            description: skill_description_from_content(&content).unwrap_or_default(),
            source_id: source.id.clone(),
            source_name: source.name.clone(),
            source_path: relative_path,
            content,
        });
    }

    Ok(())
}

fn should_skip_skill_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".git" | "node_modules" | "target" | "dist" | "build" | ".venv" | "venv")
    )
}

fn skill_name_from_content(content: &str) -> Option<String> {
    front_matter_field(content, "name").or_else(|| {
        content
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("# ").map(str::trim))
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn skill_description_from_content(content: &str) -> Option<String> {
    front_matter_field(content, "description").or_else(|| {
        content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && *line != "---")
            .find(|line| !line.contains(':'))
            .map(|line| line.chars().take(240).collect())
    })
}

fn front_matter_field(content: &str, key: &str) -> Option<String> {
    let mut lines = content.lines().map(str::trim);
    if lines.next()? != "---" {
        return None;
    }
    let prefix = format!("{}:", key);
    lines
        .take_while(|line| *line != "---")
        .find_map(|line| line.strip_prefix(&prefix).map(str::trim))
        .map(|value| value.trim_matches('"').trim_matches('\'').to_string())
        .filter(|value| !value.is_empty())
}

/// Errors that can occur during config operations.
#[derive(Debug)]
pub enum ConfigError {
    /// Could not determine config directory.
    NoConfigDir,

    /// IO error during config operations.
    Io {
        operation: String,
        source: std::io::Error,
    },

    /// Error parsing config file.
    Parse { source: serde_json::Error },

    /// The config file lists no workspace directory, or several.
    WorkspaceDirs { path: PathBuf, count: usize },

    /// Error serializing config.
    Serialize { source: serde_json::Error },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::NoConfigDir => write!(f, "Could not determine config directory"),
            ConfigError::Io { operation, source } => {
                write!(f, "Failed to {}: {}", operation, source)
            }
            ConfigError::Parse { source } => write!(f, "Failed to parse config: {}", source),
            ConfigError::WorkspaceDirs { path, count } => write!(
                f,
                "{} lists {count} workspace directories in \"workspaceDirs\". CLAI uses one. \
                 List exactly one and start CLAI again. Nothing was changed.",
                path.display()
            ),
            ConfigError::Serialize { source } => {
                write!(f, "Failed to serialize config: {}", source)
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::NoConfigDir | ConfigError::WorkspaceDirs { .. } => None,
            ConfigError::Io { source, .. } => Some(source),
            ConfigError::Parse { source } => Some(source),
            ConfigError::Serialize { source } => Some(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_manager() -> (ConfigManager, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(ClaiConfig::default()),
            config_path,
        };

        (manager, temp_dir)
    }

    #[test]
    fn test_config_manager_save_load() {
        let (manager, _temp_dir) = create_test_manager();

        manager
            .update(|config| config.scheduler_paused = true)
            .unwrap();

        assert!(manager.config_path.exists());

        let loaded = ConfigManager::load_from_file(&manager.config_path).unwrap();
        assert!(loaded.scheduler_paused);
    }

    #[test]
    fn a_config_must_list_exactly_one_workspace_directory() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("config.json");
        let load = |json: &str| {
            fs::write(&path, json).unwrap();
            ConfigManager::load_from_file(&path)
        };

        assert_eq!(
            load("{}").unwrap().workspace_dirs,
            [Path::new("~/.clai/workspaces")]
        );
        assert_eq!(
            load(r#"{"workspaceDirs": ["/srv/clai"]}"#)
                .unwrap()
                .workspace_dirs,
            [Path::new("/srv/clai")]
        );
        for (json, count) in [
            (r#"{"workspaceDirs": []}"#, 0),
            (r#"{"workspaceDirs": ["/srv/clai", "/srv/more"]}"#, 2),
        ] {
            assert_eq!(
                load(json).unwrap_err().to_string(),
                format!(
                    "{} lists {count} workspace directories in \"workspaceDirs\". CLAI uses one. \
                     List exactly one and start CLAI again. Nothing was changed.",
                    path.display()
                )
            );
        }
    }

    // Note: tests that exercised the agent-side sweep on MCP/skill-source
    // deletion have moved out of this file — agents are workspace-local now
    // and the sweep lives in commands::skills / commands::mcp_servers
    // (where a DbPool is available).

    #[test]
    fn test_discover_skills_loads_local_skill_md() {
        let temp_dir = TempDir::new().unwrap();
        let skill_dir = temp_dir.path().join("code-review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\ndescription: \"Review diffs carefully.\"\n---\n# Code Review\nReview with care.",
        )
        .unwrap();

        let source = SkillSourceConfig::new_local(
            "Local Skills".to_string(),
            temp_dir.path().display().to_string(),
        );
        let mut config = ClaiConfig::default();
        config.skill_sources.push(source.clone());

        let skills = discover_skills(&config);

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "Code Review");
        assert_eq!(skills[0].description, "Review diffs carefully.");
        assert_eq!(skills[0].source_id, source.id);
        assert_eq!(skills[0].source_path, "code-review/SKILL.md");

        let mut agent = AgentConfig::new(
            "Reviewer".to_string(),
            "Base prompt".to_string(),
            crate::config::workspace_config::ScheduleKind::Interval {
                interval_minutes: 5,
            },
        );
        agent.selected_skill_ids = vec![skills[0].id.clone()];
        let prompt =
            compose_agent_instructions(&config, &agent.description, &agent.selected_skill_ids);

        assert!(prompt.contains("Base prompt"));
        assert!(prompt.contains("## Selected Skills"));
        assert!(prompt.contains("Review with care."));
    }

    // -------------------------------------------------------------------
    // front_matter_field
    // -------------------------------------------------------------------

    #[test]
    fn front_matter_field_reads_unquoted_value() {
        let content = "---\nname: Iterative Review\ndescription: Loop reviewers\n---\nBody";
        assert_eq!(
            front_matter_field(content, "name"),
            Some("Iterative Review".to_string())
        );
        assert_eq!(
            front_matter_field(content, "description"),
            Some("Loop reviewers".to_string())
        );
    }

    #[test]
    fn front_matter_field_strips_double_and_single_quotes() {
        let content = "---\nname: \"Quoted Name\"\ndescription: 'Single quoted'\n---\n";
        assert_eq!(
            front_matter_field(content, "name"),
            Some("Quoted Name".to_string())
        );
        assert_eq!(
            front_matter_field(content, "description"),
            Some("Single quoted".to_string())
        );
    }

    #[test]
    fn front_matter_field_returns_none_without_opening_delimiter() {
        let content = "name: Not Frontmatter\n# Heading\nBody";
        assert_eq!(front_matter_field(content, "name"), None);
    }

    #[test]
    fn front_matter_field_returns_none_for_missing_key() {
        let content = "---\nname: Only Name\n---\n";
        assert_eq!(front_matter_field(content, "description"), None);
    }

    #[test]
    fn front_matter_field_filters_empty_values() {
        let content = "---\nname:\ndescription: \"\"\n---\n";
        assert_eq!(front_matter_field(content, "name"), None);
        assert_eq!(front_matter_field(content, "description"), None);
    }

    #[test]
    fn front_matter_field_stops_at_closing_delimiter() {
        // A field with the same key after the closing `---` must not be picked up.
        let content = "---\nname: First\n---\nname: Second\n";
        assert_eq!(
            front_matter_field(content, "name"),
            Some("First".to_string())
        );
    }

    // -------------------------------------------------------------------
    // skill_name_from_content
    // -------------------------------------------------------------------

    #[test]
    fn skill_name_prefers_front_matter_over_heading() {
        let content = "---\nname: \"From Front\"\n---\n# From Heading\n";
        assert_eq!(
            skill_name_from_content(content),
            Some("From Front".to_string())
        );
    }

    #[test]
    fn skill_name_falls_back_to_first_h1() {
        let content = "# My Skill\nSome body text.\n";
        assert_eq!(
            skill_name_from_content(content),
            Some("My Skill".to_string())
        );
    }

    #[test]
    fn skill_name_returns_none_when_missing() {
        let content = "Just some prose without a heading.\n";
        assert_eq!(skill_name_from_content(content), None);
    }

    #[test]
    fn skill_name_ignores_empty_h1() {
        // A `# ` with nothing after should not become the name.
        let content = "# \nReal body.\n";
        assert_eq!(skill_name_from_content(content), None);
    }

    // -------------------------------------------------------------------
    // skill_description_from_content
    // -------------------------------------------------------------------

    #[test]
    fn skill_description_prefers_front_matter() {
        let content =
            "---\ndescription: \"From front matter\"\n---\n# Heading\nLong prose paragraph.\n";
        assert_eq!(
            skill_description_from_content(content),
            Some("From front matter".to_string())
        );
    }

    #[test]
    fn skill_description_falls_back_to_first_prose_line() {
        // No front matter, first non-empty non-heading line without `:`.
        let content = "# Heading\nThis is a body paragraph.\nSecond line.\n";
        assert_eq!(
            skill_description_from_content(content),
            Some("This is a body paragraph.".to_string())
        );
    }

    #[test]
    fn skill_description_truncates_at_240_chars() {
        // Build a 300-char prose line; expect exactly 240 chars back.
        let long_prose = "a".repeat(300);
        let content = format!("# Heading\n{}\n", long_prose);
        let desc = skill_description_from_content(&content).expect("description");
        assert_eq!(desc.chars().count(), 240);
        assert!(desc.chars().all(|c| c == 'a'));
    }

    #[test]
    fn skill_description_returns_none_for_only_heading() {
        let content = "# Just a heading\n";
        assert_eq!(skill_description_from_content(content), None);
    }

    // -------------------------------------------------------------------
    // should_skip_skill_dir
    // -------------------------------------------------------------------

    #[test]
    fn should_skip_skill_dir_blocks_well_known_dirs() {
        for name in [
            ".git",
            "node_modules",
            "target",
            "dist",
            "build",
            ".venv",
            "venv",
        ] {
            assert!(
                should_skip_skill_dir(Path::new(name)),
                "expected {} to be skipped",
                name
            );
        }
    }

    #[test]
    fn should_skip_skill_dir_allows_normal_dirs() {
        assert!(!should_skip_skill_dir(Path::new("code-review")));
        assert!(!should_skip_skill_dir(Path::new("nested/dir")));
    }

    // -------------------------------------------------------------------
    // discover_skills_with_diagnostics
    // -------------------------------------------------------------------

    #[test]
    fn discover_skills_emits_disabled_diagnostic() {
        let temp_dir = TempDir::new().unwrap();
        let mut source = SkillSourceConfig::new_local(
            "Disabled".to_string(),
            temp_dir.path().display().to_string(),
        );
        source.enabled = false;
        let mut config = ClaiConfig::default();
        config.skill_sources.push(source);

        let (skills, diagnostics) = discover_skills_with_diagnostics(&config);
        assert!(skills.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].ok);
        assert_eq!(diagnostics[0].skill_count, 0);
        assert_eq!(
            diagnostics[0].message.as_deref(),
            Some("Source is disabled.")
        );
    }

    #[test]
    fn discover_skills_emits_no_local_path_diagnostic_for_git_source() {
        // Enabled Git skill source whose clone has not produced a local_path
        // yet must surface an actionable diagnostic asking the user to refresh.
        let mut config = ClaiConfig::default();
        config.skill_sources.push(SkillSourceConfig::new_git(
            "Awaiting clone".to_string(),
            "https://example.invalid/skills.git".to_string(),
            None,
            None,
        ));

        let (skills, diagnostics) = discover_skills_with_diagnostics(&config);
        assert!(skills.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert!(!diagnostics[0].ok);
        assert_eq!(diagnostics[0].skill_count, 0);
        assert!(diagnostics[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("no local path yet"));
    }

    #[test]
    fn discover_skills_emits_missing_path_diagnostic() {
        let mut config = ClaiConfig::default();
        config.skill_sources.push(SkillSourceConfig::new_local(
            "Ghost".to_string(),
            "/definitely/does/not/exist/clai-qa-bogus".to_string(),
        ));

        let (skills, diagnostics) = discover_skills_with_diagnostics(&config);
        assert!(skills.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert!(!diagnostics[0].ok);
        assert!(diagnostics[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("does not exist"));
    }

    #[test]
    fn discover_skills_sorts_results_case_insensitively() {
        let temp_dir = TempDir::new().unwrap();
        let zeta = temp_dir.path().join("zeta");
        let alpha = temp_dir.path().join("alpha");
        std::fs::create_dir_all(&zeta).unwrap();
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::write(zeta.join("SKILL.md"), "# Zeta Skill\nBody.\n").unwrap();
        std::fs::write(alpha.join("SKILL.md"), "# alpha skill\nBody.\n").unwrap();

        let mut config = ClaiConfig::default();
        config.skill_sources.push(SkillSourceConfig::new_local(
            "Two".to_string(),
            temp_dir.path().display().to_string(),
        ));

        let skills = discover_skills(&config);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "alpha skill");
        assert_eq!(skills[1].name, "Zeta Skill");
    }

    // -------------------------------------------------------------------
    // compose_agent_instructions
    // -------------------------------------------------------------------

    #[test]
    fn compose_returns_base_when_no_skills_selected() {
        let config = ClaiConfig::default();
        let prompt = compose_agent_instructions(&config, "BASE-PROMPT", &[]);
        assert_eq!(prompt, "BASE-PROMPT");
        assert!(!prompt.contains("Selected Skills"));
    }

    #[test]
    fn legacy_provider_connection_is_backfilled_without_saving() {
        use crate::assistant::types::ProviderConnection;
        // A pre-split config entry: protocol under the old `providerId` key,
        // no `protocolId`.
        let legacy = r#"{
            "id": "abc",
            "name": "Claude Code",
            "providerId": "claude-code",
            "authMode": "subscription_login",
            "secretRef": "provider-connection::abc",
            "modelId": "",
            "enabled": true,
            "createdAt": 1,
            "updatedAt": 2
        }"#;
        let mut config = ClaiConfig::default();
        // Register the bundled skill source up front so it needs no save.
        bundled::ensure_bundled_skill_source(&mut config);
        config
            .provider_connections
            .push(serde_json::from_str::<ProviderConnection>(legacy).expect("legacy must parse"));

        assert!(
            !prepare_loaded_config(&mut config),
            "a legacy connection alone must not rewrite the user's config"
        );
        let conn = &config.provider_connections[0];
        assert_eq!(conn.protocol_id, "claude-code", "protocol backfilled");
        assert_eq!(conn.provider_id, "claude-code", "brand preserved");
    }

    #[test]
    fn normalize_provider_connections_fills_only_missing_ids() {
        use crate::assistant::types::{AuthMode, ProviderConnection};
        let connection = |protocol_id: &str, provider_id: &str| ProviderConnection {
            id: "x".into(),
            name: "x".into(),
            protocol_id: protocol_id.into(),
            provider_id: provider_id.into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: None,
            secret_ref: "provider-connection::x".into(),
            model_id: String::new(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        };
        let mut config = ClaiConfig {
            provider_connections: vec![connection("openai", "groq"), connection("openai", "")],
            ..Default::default()
        };

        normalize_provider_connections(&mut config);

        let ids: Vec<_> = config
            .provider_connections
            .iter()
            .map(|c| (c.protocol_id.as_str(), c.provider_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            [("openai", "groq"), ("openai", "openai")],
            "current shape untouched; a missing brand defaults to the protocol"
        );
    }

    #[test]
    fn compose_returns_base_when_selected_id_is_unknown() {
        // Stale skill id in agent config must not corrupt the prompt — it
        // should silently fall through to the base description.
        let config = ClaiConfig::default();
        let prompt =
            compose_agent_instructions(&config, "BASE", &["nonexistent:skill-id".to_string()]);
        assert_eq!(prompt, "BASE");
    }
}
