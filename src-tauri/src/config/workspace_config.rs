use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config::{bundled, AppConfig, SkillSourceKind};
use crate::config::{
    ExecutionCapabilityConfig, FilesystemPathAccess, FilesystemPathGrant, ShellAccessMode,
};

/// Bumped to 2 when teammates moved to the app-level library: a config written
/// by this build has a `mainAgent` and assignments where an older build expects
/// an `agents` array and a `defaultAgentId`. The number is the signal a
/// downgraded build needs to say "this file is newer than me" rather than read
/// it as an empty workspace.
///
/// Bumped to 3 when the sixth field of a cron expression changed from a
/// trailing year to leading seconds; see [`upgrade_schedule`].
const WORKSPACE_CONFIG_VERSION: u32 = 3;

#[derive(Debug)]
pub enum WorkspaceConfigError {
    Io {
        operation: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    Serialize {
        source: serde_json::Error,
    },
}

impl std::fmt::Display for WorkspaceConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceConfigError::Io {
                operation,
                path,
                source,
            } => write!(f, "Failed to {} {}: {}", operation, path.display(), source),
            WorkspaceConfigError::Parse { path, source } => {
                write!(f, "Failed to parse {}: {}", path.display(), source)
            }
            WorkspaceConfigError::Serialize { source } => {
                write!(f, "Failed to serialize workspace config: {}", source)
            }
        }
    }
}

impl std::error::Error for WorkspaceConfigError {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSchedule {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub paused: bool,
    /// How the next run is computed. `Interval` (current behavior) fires
    /// `N` minutes after the previous completion. `Cron` fires at the
    /// next wall-clock time matching a Vixie-style expression in a
    /// user-chosen IANA timezone.
    #[serde(default)]
    pub kind: ScheduleKind,
    /// Unix-ms wall-clock time when this workspace's manager should run
    /// next. `None` means "as soon as possible" — used for first-time
    /// scheduling before any tick has happened, and as the explicit
    /// "clear" value when the schedule is disabled.
    ///
    /// Persisting this is what survives an app restart: without it, the
    /// scheduler's in-memory next_run_at resets to the
    /// "ready-now" state on startup and every scheduled workspace fires
    /// immediately. The runner writes this after each completed tick;
    /// `apply_workspace_schedule` reads it when (re)creating the live
    /// instance so the live schedule resumes from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_unix_ms: Option<i64>,
}

/// Discriminated union describing *how* the manager's next run is
/// computed. Stored inline on [`WorkspaceSchedule`] and consumed by
/// [`crate::agents::schedule::compute_next_run_at`].
///
/// Note the dual rename: `rename_all = "camelCase"` only affects
/// **variant** names (so the JSON tag reads as `"interval"` /
/// `"cron"`); `rename_all_fields = "camelCase"` is the separate
/// attribute that also renames the **fields inside each variant**.
/// Without it, the JSON would need snake_case field names like
/// `interval_minutes`, but the frontend (and serde-style consistency
/// with the rest of the config) sends `intervalMinutes`. Earlier
/// shipping omitted `rename_all_fields` plus had a `#[serde(default)]`
/// on `interval_minutes`, which silently turned the missing field
/// into `0` and tripped the "interval must be ≥1" validator —
/// surfacing as a confusing save error when the user's interval was
/// actually 24h.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "bindings.ts")]
pub enum ScheduleKind {
    /// Fire `N` minutes after the previous completion. Stable in the
    /// face of long-running tasks: a tick that takes 10 minutes pushes
    /// the next fire 10 minutes later, guaranteeing inter-run quiet
    /// time. Doesn't let the user pin to a particular clock-time — for
    /// that, use `Cron`.
    Interval { interval_minutes: u32 },
    /// Fire at the next wall-clock time matching a 5-field Vixie cron
    /// expression in the given IANA timezone (e.g. `0 9 * * 1-5` in
    /// `America/New_York` = weekdays at 9am NY-local across DST). A sixth,
    /// leading field selects seconds: `*/15 * * * * *` = every 15 s.
    Cron {
        expression: String,
        /// IANA timezone name. Empty / unknown values are rejected by
        /// `compute_next_run_at` at save time so an invalid string can't
        /// silently fall through to UTC.
        timezone: String,
    },
}

impl Default for ScheduleKind {
    fn default() -> Self {
        Self::Interval {
            interval_minutes: 0,
        }
    }
}

/// The schedule as every UI surface reports it: the workspace snapshot, the
/// rail locator and the Fleet card.
///
/// It exists because those three derived the same three fields from
/// [`WorkspaceSchedule`] independently and did not agree on the disabled case:
/// the snapshot zeroed `paused` and dropped the cadence, the rail locator
/// passed `paused` through. No production write path can produce a disabled
/// schedule that is still paused — `workspace_set_schedule` clears the pause
/// when it disables, `workspace_set_schedule_paused` refuses while disabled,
/// and a fork clears both — so the disagreement needs a hand-edited
/// `config.json` to show. The point of deriving it once is that a future edit
/// to any one of the three cannot silently reintroduce a difference.
///
/// The rule: a disabled schedule has no cadence, is not paused, and never
/// fires, whatever the persisted fields say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleSurface {
    pub enabled: bool,
    /// Only meaningful when `enabled`; always `false` otherwise.
    pub paused: bool,
    /// `None` unless `enabled` — a cadence label for a schedule that cannot
    /// fire is a promise the app does not keep.
    pub kind: Option<ScheduleKind>,
    /// Why no next run can be computed, in words for the user. `None` when
    /// the schedule is valid or not `enabled`; set even while `paused`.
    pub error: Option<String>,
}

impl ScheduleSurface {
    /// Whether a countdown to the next run is worth showing — and, therefore,
    /// whether the in-memory scheduler is worth consulting at all.
    ///
    /// A paused workspace keeps its `next_run_at` in memory so resuming picks
    /// up where it left off, but that instant does not advance while paused,
    /// so rendering a countdown off it would tick down to a run that never
    /// happens. An invalid schedule has no next run to count down to.
    pub fn wants_countdown(&self) -> bool {
        self.enabled && !self.paused && self.error.is_none()
    }
}

impl WorkspaceSchedule {
    /// Derive the [`ScheduleSurface`] for this schedule.
    pub fn surface(&self) -> ScheduleSurface {
        if !self.enabled {
            return ScheduleSurface::default();
        }
        let now = chrono::Utc::now().timestamp_millis();
        ScheduleSurface {
            enabled: true,
            paused: self.paused,
            kind: Some(self.kind.clone()),
            error: crate::agents::schedule::compute_next_run_at(&self.kind, now).err(),
        }
    }
}

/// A workspace's own configuration, as the rest of the app works with it.
///
/// The workspace owns exactly two kinds of agent state: its local Main agent —
/// editable here and nowhere else — and the [`WorkspaceAssignment`]s that point
/// at app-level teammate definitions. Shared teammate behavior is never copied
/// into this file; the roster the runtime executes against is built on demand by
/// [`crate::config::global_agents::resolve_roster`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    from = "WorkspaceConfigFile",
    into = "WorkspaceConfigFile"
)]
pub struct WorkspaceConfig {
    #[serde(default = "default_workspace_config_version")]
    pub version: u32,
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Unix ms when the most recent run (scheduled or run-now) completed in
    /// this workspace. Compared against `last_opened_at` to derive the
    /// workspace rail's "unread" indicator. 0 = no completion recorded yet.
    #[serde(default)]
    pub last_run_completed_at: i64,
    /// Unix ms when the user last opened (viewed) this workspace in the UI.
    /// Deliberately separate from `updated_at`: bumping that on every open
    /// would reorder the rail's recency sort just by looking at a workspace.
    #[serde(default)]
    pub last_opened_at: i64,
    /// Unix ms when the user starred this workspace in the rail, or 0 when
    /// not starred. Stored as a timestamp (not a bool) so the UI can sort
    /// recently-starred entries first if it ever wants to; `> 0` = starred.
    #[serde(default)]
    pub starred_at: i64,
    #[serde(default)]
    pub schedule: WorkspaceSchedule,
    /// The workspace's own Main agent — the one the schedule runs and the user
    /// chats with. `None` means this workspace has no usable agent (never set
    /// up, or a legacy Main that could not be recovered): every execution entry
    /// point reports the setup state instead of guessing a replacement.
    #[serde(default)]
    pub main_agent: Option<WorkspaceAgent>,
    /// Local identities for the app-level teammate definitions assigned here.
    #[serde(default)]
    pub assignments: Vec<WorkspaceAssignment>,
    /// Project context shared by every agent working in this workspace.
    #[serde(default)]
    pub context: String,
    /// Filesystem grants every agent in this workspace receives, on top of its
    /// own. Workspace-wide access is configured here, deliberately, rather than
    /// accumulated from in-run approvals.
    #[serde(default)]
    pub filesystem_grants: Vec<FilesystemPathGrant>,
    /// Workspaces this one may exchange work with. Two workspaces are
    /// connected only while each lists the other.
    #[serde(default)]
    pub connected_workspace_ids: Vec<String>,
    /// The user paused work from connected workspaces. The connections stay.
    #[serde(default)]
    pub refuses_workspace_work: bool,
    /// What the workspace does and what to send it, in the user's words, for
    /// the agents of connected workspaces. Empty when there is none.
    #[serde(default)]
    pub service_description: String,
}

/// A teammate definition made callable inside one workspace.
///
/// The assignment is the local, tool-addressable identity (`workspaceAgentId`);
/// the behavior stays in the app-level definition so one edit reaches every
/// workspace using it. Only the strictly local overlays live here: whether the
/// teammate is enabled, the extra context that specializes it for this project,
/// and the path grants approved for it in this workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAssignment {
    pub id: String,
    pub agent_definition_id: String,
    pub enabled: bool,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub filesystem_grants: Vec<FilesystemPathGrant>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The on-disk shape of `config.json`.
///
/// It exists to keep one piece of history out of the rest of the app: configs
/// written before the agent library stored a flat `agents` array with a
/// `defaultAgentId` pointer. Reading is tolerant of that shape (see
/// [`recover_legacy_main`]); writing only ever produces the current one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceConfigFile {
    #[serde(default = "default_workspace_config_version")]
    version: u32,
    id: String,
    title: String,
    created_at: i64,
    updated_at: i64,
    #[serde(default)]
    last_run_completed_at: i64,
    #[serde(default)]
    last_opened_at: i64,
    #[serde(default)]
    starred_at: i64,
    #[serde(default)]
    schedule: WorkspaceSchedule,
    /// Legacy selector for the Main agent inside `agents`. Read for recovery,
    /// never written again.
    #[serde(default, skip_serializing)]
    default_agent_id: String,
    /// Legacy flat agent list. Kept as raw JSON so one malformed teammate
    /// cannot stop the workspace — or its Main — from loading. Never written.
    #[serde(default, skip_serializing)]
    agents: Vec<serde_json::Value>,
    /// `None` = the key is absent, i.e. a config written before the agent
    /// library, which is the only case that may recover a legacy Main.
    /// `Some(Null)` = deliberately unconfigured, and must stay that way.
    #[serde(default, deserialize_with = "deserialize_present")]
    main_agent: Option<serde_json::Value>,
    #[serde(default)]
    assignments: Vec<WorkspaceAssignment>,
    #[serde(default)]
    context: String,
    #[serde(default)]
    filesystem_grants: Vec<FilesystemPathGrant>,
    #[serde(default)]
    connected_workspace_ids: Vec<String>,
    #[serde(default)]
    refuses_workspace_work: bool,
    #[serde(default)]
    service_description: String,
}

/// Distinguishes an absent key from an explicit `null`: serde only calls a
/// field's `deserialize_with` when the key is present, so absence falls through
/// to `Default` (`None`) while `null` arrives here and becomes `Some(Null)`.
fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// Recover the Main from a pre-library config: exactly the agent the workspace
/// had selected as its default, with its id and local policy intact.
///
/// Everything else in `agents` was a teammate, and teammates are now app-level
/// definitions the user re-creates deliberately — guessing one by position or
/// name would silently hand a stranger's instructions and grants to a live
/// agent. An absent selector, no match, an ambiguous match, or an unparsable
/// entry all mean "unconfigured": the workspace opens in its setup state with
/// its files and history intact.
fn recover_legacy_main(
    agents: &[serde_json::Value],
    default_agent_id: &str,
) -> Option<WorkspaceAgent> {
    if default_agent_id.is_empty() {
        return None;
    }
    let mut selected = agents.iter().filter(|agent| {
        agent.get("id").and_then(serde_json::Value::as_str) == Some(default_agent_id)
    });
    let main = selected.next()?;
    if selected.next().is_some() {
        return None;
    }
    serde_json::from_value(main.clone()).ok()
}

/// Before version 3, a six-field cron expression ended in a year. The text
/// alone can't tell that form from leading seconds, so the version decides.
fn upgrade_schedule(mut schedule: WorkspaceSchedule, version: u32) -> WorkspaceSchedule {
    if version < 3 {
        if let ScheduleKind::Cron { expression, .. } = &mut schedule.kind {
            *expression = crate::agents::schedule::drop_wildcard_year(expression);
        }
    }
    schedule
}

impl From<WorkspaceConfigFile> for WorkspaceConfig {
    fn from(file: WorkspaceConfigFile) -> Self {
        let main_agent = match file.main_agent {
            // Current format. An unparsable value is a configuration error, not
            // an invitation to resurrect a legacy agent behind the user's back.
            Some(value) => serde_json::from_value::<WorkspaceAgent>(value).ok(),
            None => recover_legacy_main(&file.agents, &file.default_agent_id),
        };
        Self {
            version: file.version,
            id: file.id,
            title: file.title,
            created_at: file.created_at,
            updated_at: file.updated_at,
            last_run_completed_at: file.last_run_completed_at,
            last_opened_at: file.last_opened_at,
            starred_at: file.starred_at,
            schedule: upgrade_schedule(file.schedule, file.version),
            main_agent,
            assignments: file.assignments,
            context: file.context,
            filesystem_grants: file.filesystem_grants,
            connected_workspace_ids: file.connected_workspace_ids,
            refuses_workspace_work: file.refuses_workspace_work,
            service_description: file.service_description,
        }
    }
}

impl From<WorkspaceConfig> for WorkspaceConfigFile {
    fn from(config: WorkspaceConfig) -> Self {
        // `Some(Null)` rather than `None`: the next load must read a written
        // "no Main" as deliberate instead of retrying legacy recovery.
        let main_agent =
            Some(serde_json::to_value(&config.main_agent).unwrap_or(serde_json::Value::Null));
        Self {
            // Every file this writes has the current shape, so it declares the
            // current version regardless of what the loaded one claimed.
            version: WORKSPACE_CONFIG_VERSION,
            id: config.id,
            title: config.title,
            created_at: config.created_at,
            updated_at: config.updated_at,
            last_run_completed_at: config.last_run_completed_at,
            last_opened_at: config.last_opened_at,
            starred_at: config.starred_at,
            schedule: config.schedule,
            default_agent_id: String::new(),
            agents: Vec::new(),
            main_agent,
            assignments: config.assignments,
            context: config.context,
            filesystem_grants: config.filesystem_grants,
            connected_workspace_ids: config.connected_workspace_ids,
            refuses_workspace_work: config.refuses_workspace_work,
            service_description: config.service_description,
        }
    }
}

/// Every save writes the version, so a file without one is treated as the
/// oldest format.
fn default_workspace_config_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAgent {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    #[serde(default)]
    pub selected_skills: Vec<SkillRef>,
    #[serde(default)]
    pub selected_mcp_servers: Vec<McpRef>,
    #[serde(default)]
    pub provider_connection_ids: Vec<String>,
    #[serde(default)]
    pub execution: ExecutionCapabilityConfig,
    /// The procedurally drawn face, picked by the user from a row of
    /// candidates. `None` for the Main (fixed face) and for agents saved
    /// before faces existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<AgentAvatarRef>,
    pub created_at: i64,
    /// Set by every write, through [`WorkspaceAgent::touch`]. The Main's
    /// settings form saves only against the value it loaded, so a writer that
    /// skipped it (an approval saved while the form is open) would be
    /// silently overwritten.
    pub updated_at: i64,
}

/// A picked face: the seed and the generator version it was picked against.
/// The two always travel together — a seed rendered by a different generator
/// version is a different face. The version is recorded from day one (it
/// cannot be back-filled) so a future redrawn generator can keep rendering
/// old seeds with the old parts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AgentAvatarRef {
    pub seed: String,
    pub generator_version: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "camelCase")]
pub enum SkillRef {
    Bundled { slug: String },
    Personal { slug: String },
    Remote { url: String, slug: String },
}

/// Reference to an AppConfig MCP server, stored by server id. The id is
/// resolved to a display name at render time. Legacy configs stored
/// `{ "name": ... }` refs; those deserialize with an empty id and are
/// dropped on [`load`] — users re-attach the server instead of CLAI
/// guessing a name→id migration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpRef {
    #[serde(default)]
    pub id: String,
    /// Context-bar toggle for the workspace manager: `true` keeps the server
    /// attached to the workspace conversation but excluded from sessions and
    /// scheduled runs. An absent key or `false` means enabled; member agents
    /// never set it. Legacy workspace-level `disabledMcpServers` keys are
    /// ignored by serde and disappear on the next save.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

impl WorkspaceConfig {
    pub fn new(id: String, title: String, now: i64, manager_id: String) -> Self {
        Self {
            version: WORKSPACE_CONFIG_VERSION,
            id,
            title,
            created_at: now,
            updated_at: now,
            last_run_completed_at: 0,
            last_opened_at: 0,
            starred_at: 0,
            schedule: WorkspaceSchedule::default(),
            main_agent: Some(WorkspaceAgent::new_manager(manager_id, now)),
            assignments: Vec::new(),
            context: String::new(),
            filesystem_grants: Vec::new(),
            connected_workspace_ids: Vec::new(),
            refuses_workspace_work: false,
            service_description: String::new(),
        }
    }

    /// Id of this workspace's Main agent, or `""` when it has none. Callers
    /// that need to *execute* should match on [`Self::main_agent`] instead: an
    /// empty id matches no agent, which is the intended setup-state behavior
    /// for comparisons like "is this row the Main?".
    pub fn main_agent_id(&self) -> &str {
        self.main_agent
            .as_ref()
            .map_or("", |agent| agent.id.as_str())
    }

    /// The assignment carrying this local agent id, if any. Assignment ids and
    /// the Main's id share one namespace: both are `workspaceAgentId`s.
    pub fn assignment(&self, workspace_agent_id: &str) -> Option<&WorkspaceAssignment> {
        self.assignments
            .iter()
            .find(|assignment| assignment.id == workspace_agent_id)
    }

    /// Attach the first enabled provider connection to the manager agent, so a
    /// freshly created workspace is immediately usable without a trip to
    /// Settings. No-op when there are no enabled connections.
    pub fn attach_default_provider(
        &mut self,
        connections: &[crate::assistant::types::ProviderConnection],
        now: i64,
    ) {
        let Some(first) = connections.iter().find(|c| c.enabled) else {
            return;
        };
        if let Some(main) = self.main_agent.as_mut() {
            main.provider_connection_ids = vec![first.id.clone()];
            main.touch(now);
        }
        self.updated_at = now;
    }
}

/// Build the default sandbox config for a new agent. Every fresh agent —
/// manager, sub-agent, or template-instantiated — ships with the host
/// `$HOME` granted read-only so it can read user dotfiles (`.gitconfig`,
/// `.bashrc`, ...) the way the user's shell would. The user can ×-remove
/// it in agent settings to harden any specific agent.
pub fn default_agent_execution() -> ExecutionCapabilityConfig {
    let mut execution = ExecutionCapabilityConfig::default();
    if let Some(home) = dirs::home_dir() {
        let path = home.display().to_string();
        execution.filesystem.extra_paths.push(FilesystemPathGrant {
            path,
            access: FilesystemPathAccess::ReadOnly,
            origin: None,
        });
    }
    // Generic file operations run through `bash_exec`, so a shell-off agent has
    // no filesystem at all — it cannot read its own memory or write an artifact.
    // Start every new agent in Restricted mode, which asks only before the
    // commands on its ask-first list; the user can still set it back to off in
    // agent settings.
    execution.shell.mode = ShellAccessMode::Restricted;
    // The keyring, so `gh` and git credentials work, where the bus can be
    // filtered to it; otherwise no bus. Agents saved before keep theirs.
    execution.sandbox.session_bus = super::SandboxSessionBusConfig::for_new_agent(
        crate::assistant::sandbox::status().session_bus_filter_available,
    );
    execution
}

impl WorkspaceAgent {
    pub fn new_manager(id: String, now: i64) -> Self {
        // A freshly created workspace should be ready to work without a detour
        // to Settings: give its manager restricted shell access (sandboxed
        // bash_exec with the default ask-first list) and web access by default.
        // The user can still tighten either in agent settings.
        let mut execution = default_agent_execution();
        execution.web.enabled = true;
        Self {
            id,
            name: "Manager".to_string(),
            description: String::new(),
            enabled: true,
            selected_skills: Vec::new(),
            selected_mcp_servers: Vec::new(),
            provider_connection_ids: Vec::new(),
            execution,
            avatar: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Records a write at `now`. The value always grows, within one
    /// millisecond or across a clock step back too, so a save against the
    /// value a form loaded never misses a write made since.
    pub fn touch(&mut self, now: i64) {
        self.updated_at = now.max(self.updated_at + 1);
    }
}

pub fn config_path(root: &Path) -> PathBuf {
    root.join(".clai").join("config.json")
}

pub fn data_path(root: &Path) -> PathBuf {
    root.join(".clai").join("data.sqlite")
}

pub fn load(root: &Path) -> Result<WorkspaceConfig, WorkspaceConfigError> {
    let path = config_path(root);
    let contents = fs::read_to_string(&path).map_err(|source| WorkspaceConfigError::Io {
        operation: "read",
        path: path.clone(),
        source,
    })?;
    let mut config: WorkspaceConfig = serde_json::from_str(&contents)
        .map_err(|source| WorkspaceConfigError::Parse { path, source })?;
    prune_legacy_mcp_refs(&mut config);
    Ok(config)
}

/// Drops MCP refs without a server id. Legacy configs referenced servers
/// by name; those refs are removed on load (the next save persists the
/// removal) and the user re-attaches the server from the UI.
fn prune_legacy_mcp_refs(config: &mut WorkspaceConfig) {
    if let Some(main) = config.main_agent.as_mut() {
        main.selected_mcp_servers
            .retain(|mcp_ref| !mcp_ref.id.is_empty());
    }
}

/// Filename of the one-time copy taken before a pre-library config is rewritten.
pub const LEGACY_BACKUP_FILE: &str = "config.pre-agent-library.json";

pub fn save(root: &Path, config: &WorkspaceConfig) -> Result<(), WorkspaceConfigError> {
    let path = config_path(root);
    back_up_legacy_config(&path);
    let parent = path.parent().unwrap_or(root);
    fs::create_dir_all(parent).map_err(|source| WorkspaceConfigError::Io {
        operation: "create directory",
        path: parent.to_path_buf(),
        source,
    })?;

    let json = serde_json::to_string_pretty(config)
        .map_err(|source| WorkspaceConfigError::Serialize { source })?;
    let temp_path = path.with_extension("json.tmp");
    let mut file = fs::File::create(&temp_path).map_err(|source| WorkspaceConfigError::Io {
        operation: "create",
        path: temp_path.clone(),
        source,
    })?;
    file.write_all(json.as_bytes())
        .map_err(|source| WorkspaceConfigError::Io {
            operation: "write",
            path: temp_path.clone(),
            source,
        })?;
    file.sync_all().map_err(|source| WorkspaceConfigError::Io {
        operation: "sync",
        path: temp_path.clone(),
        source,
    })?;
    fs::rename(&temp_path, &path).map_err(|source| WorkspaceConfigError::Io {
        operation: "rename",
        path,
        source,
    })?;
    Ok(())
}

/// Copy a pre-agent-library config aside, once, before anything overwrites it.
///
/// The current format stores one `mainAgent`; the teammates that used to live in
/// the flat `agents` array are not migrated, because a shared definition is a
/// deliberate act and guessing one from an old row would hand a stranger's
/// instructions and grants to a live agent. But the first save — which can be as
/// innocent as opening the workspace — rewrites the file, and the user cannot
/// re-create by hand what they can no longer read. This keeps the original
/// exactly once, next to the config.
///
/// Best effort: a failure here must never stop a workspace from saving. The
/// backup is a courtesy, not a transaction.
fn back_up_legacy_config(path: &Path) {
    let backup = path.with_file_name(LEGACY_BACKUP_FILE);
    if backup.exists() {
        return;
    }
    let Ok(contents) = fs::read_to_string(path) else {
        return;
    };
    // Cheap first: every config this build writes contains the key, so the
    // common case costs a substring scan rather than a JSON parse.
    if contents.contains("\"mainAgent\"") {
        return;
    }
    let Ok(existing) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return;
    };
    // Only a config that still has the old shape is worth keeping: a
    // `mainAgent` key means this file was already written by a current build.
    if existing.get("mainAgent").is_some() {
        return;
    }
    let legacy_agents = existing
        .get("agents")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    if legacy_agents == 0 {
        return;
    }
    if let Err(error) = fs::write(&backup, &contents) {
        tracing::warn!(
            path = %backup.display(),
            "Could not keep a copy of the pre-agent-library config: {}",
            error
        );
        return;
    }
    tracing::info!(
        path = %backup.display(),
        agents = legacy_agents,
        "Kept a copy of the pre-agent-library workspace config before rewriting it"
    );
}

/// Process-wide lock serializing read-modify-write cycles on workspace
/// config files. One lock for all workspaces: writes are rare and tiny,
/// so contention is negligible and a per-root map isn't worth the
/// bookkeeping.
static UPDATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Atomically read-modify-write a workspace's `config.json`.
///
/// Every writer that loads the config, mutates it, and saves it back
/// MUST go through this function. Bare `load` → mutate → `save`
/// sequences race with each other as lost updates: the agent runner's
/// run-completion persist (the `schedule.next_run_at_unix_ms` anchor)
/// was clobbered by `workspace_mark_opened`, which the FE invokes the
/// moment a run ends while the user is viewing that workspace — the
/// two cycles deterministically overlapped and whichever saved last
/// won. The reverted (past) anchor then re-fired the schedule on every
/// app restart.
///
/// The `mutate` closure may return `Err` to abort; nothing is written
/// then. `on_saved` runs after the successful save while the update lock
/// is STILL HELD, so derived state (the in-memory workspace index) is
/// refreshed in the same critical section as the file: two racing
/// updaters can no longer publish their snapshots out of order and leave
/// the index one revision behind disk. Keep `on_saved` short and never
/// re-enter this function from it — the lock is not reentrant.
///
/// Crate-internal on purpose: `AppState::update_workspace_config` and
/// `update_workspace_config_at` are the only intended callers — they wire
/// the index refresh in as `on_saved`.
pub(crate) fn update<R>(
    root: &Path,
    mutate: impl FnOnce(&mut WorkspaceConfig) -> Result<R, String>,
    on_saved: impl FnOnce(&WorkspaceConfig) -> Result<(), String>,
) -> Result<(R, WorkspaceConfig), String> {
    let _guard = UPDATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut config = load(root).map_err(|e| e.to_string())?;
    let value = mutate(&mut config)?;
    save(root, &config).map_err(|e| e.to_string())?;
    on_saved(&config)?;
    Ok((value, config))
}

pub fn skill_ids_to_refs(config: &AppConfig, ids: &[String]) -> Vec<SkillRef> {
    ids.iter()
        .map(|id| {
            let Some((source_id, slug)) = id.split_once(':') else {
                return SkillRef::Personal { slug: id.clone() };
            };
            let Some(source) = config
                .skill_sources
                .iter()
                .find(|source| source.id == source_id)
            else {
                return SkillRef::Personal { slug: id.clone() };
            };
            if bundled::is_bundled_source(source) {
                SkillRef::Bundled {
                    slug: slug.to_string(),
                }
            } else if bundled::is_personal_source(source) {
                SkillRef::Personal {
                    slug: slug.to_string(),
                }
            } else if let SkillSourceKind::Git { uri, .. } = &source.source {
                SkillRef::Remote {
                    url: uri.clone(),
                    slug: slug.to_string(),
                }
            } else {
                SkillRef::Personal { slug: id.clone() }
            }
        })
        .collect()
}

pub fn refs_to_skill_ids(config: &AppConfig, refs: &[SkillRef]) -> Vec<String> {
    refs.iter()
        .filter_map(|skill_ref| match skill_ref {
            SkillRef::Bundled { slug } => config
                .skill_sources
                .iter()
                .find(|source| bundled::is_bundled_source(source))
                .map(|source| format!("{}:{}", source.id, slug)),
            SkillRef::Personal { slug } => config
                .skill_sources
                .iter()
                .find(|source| bundled::is_personal_source(source))
                .map(|source| format!("{}:{}", source.id, slug))
                .or_else(|| Some(slug.clone())),
            SkillRef::Remote { url, slug } => config
                .skill_sources
                .iter()
                .find(|source| match &source.source {
                    SkillSourceKind::Git { uri, .. } => uri == url,
                    SkillSourceKind::Local { .. } => false,
                })
                .map(|source| format!("{}:{}", source.id, slug)),
        })
        .collect()
}

pub fn mcp_ids_to_refs(ids: &[String]) -> Vec<McpRef> {
    ids.iter()
        .map(|id| McpRef {
            id: id.clone(),
            disabled: false,
        })
        .collect()
}

/// Every attached server id, the context-bar toggle notwithstanding. Use for
/// Settings surfaces that edit attachment; sessions and runs must use
/// [`enabled_mcp_ids`] instead.
pub fn refs_to_mcp_ids(refs: &[McpRef]) -> Vec<String> {
    refs.iter().map(|mcp_ref| mcp_ref.id.clone()).collect()
}

/// The effective enabled set consumed by sessions and scheduled runs.
pub fn enabled_mcp_ids(refs: &[McpRef]) -> Vec<String> {
    refs.iter()
        .filter(|mcp_ref| !mcp_ref.disabled)
        .map(|mcp_ref| mcp_ref.id.clone())
        .collect()
}

/// Attached-but-toggled-off servers (the context-bar badges).
pub fn disabled_mcp_ids(refs: &[McpRef]) -> Vec<String> {
    refs.iter()
        .filter(|mcp_ref| mcp_ref.disabled)
        .map(|mcp_ref| mcp_ref.id.clone())
        .collect()
}

/// Rebuilds an agent's MCP refs from a Settings save. The request carries
/// attachment only (which servers are checked); the context-bar `disabled`
/// flag is preserved for ids that stay attached and dropped together with
/// the ref when a server is unchecked.
pub fn merge_mcp_selection(previous: &[McpRef], requested_ids: &[String]) -> Vec<McpRef> {
    requested_ids
        .iter()
        .map(|id| McpRef {
            id: id.clone(),
            disabled: previous
                .iter()
                .any(|mcp_ref| mcp_ref.id == *id && mcp_ref.disabled),
        })
        .collect()
}

#[cfg(test)]
mod schedule_surface_tests {
    use super::*;

    fn schedule(enabled: bool, paused: bool, kind: ScheduleKind) -> WorkspaceSchedule {
        WorkspaceSchedule {
            enabled,
            paused,
            kind,
            next_run_at_unix_ms: None,
        }
    }

    fn cron() -> ScheduleKind {
        ScheduleKind::Cron {
            expression: "0 9 * * 1-5".to_string(),
            timezone: "America/New_York".to_string(),
        }
    }

    #[test]
    fn enabled_schedule_surfaces_its_cadence_and_wants_a_countdown() {
        let surface = schedule(true, false, cron()).surface();

        assert_eq!(
            surface,
            ScheduleSurface {
                enabled: true,
                paused: false,
                kind: Some(cron()),
                error: None,
            }
        );
        assert!(surface.wants_countdown());
    }

    #[test]
    fn paused_schedule_keeps_its_cadence_but_wants_no_countdown() {
        let surface = schedule(true, true, cron()).surface();

        assert!(surface.enabled);
        assert!(surface.paused);
        assert_eq!(surface.kind, Some(cron()));
        assert!(
            !surface.wants_countdown(),
            "a paused schedule's next_run_at does not advance, so a countdown \
             off it would tick down to a run that never fires"
        );
    }

    #[test]
    fn disabled_schedule_reports_no_cadence_and_is_never_paused() {
        // `enabled: false, paused: true` is only reachable through a
        // hand-edited config.json — every command that disables a schedule
        // clears the pause. It is the case the three copies of this derivation
        // disagreed on, so it is the case worth pinning.
        let surface = schedule(false, true, cron()).surface();

        assert_eq!(surface, ScheduleSurface::default());
        assert!(
            !surface.paused,
            "a disabled schedule is not paused, it is off"
        );
        assert!(surface.kind.is_none());
        assert!(!surface.wants_countdown());
    }

    #[test]
    fn interval_cadence_survives_the_round_trip() {
        let kind = ScheduleKind::Interval {
            interval_minutes: 45,
        };

        assert_eq!(
            schedule(true, false, kind.clone()).surface().kind,
            Some(kind)
        );
    }

    #[test]
    fn only_an_enabled_invalid_schedule_reports_an_error() {
        let cron = |expression: &str| ScheduleKind::Cron {
            expression: expression.to_string(),
            timezone: "UTC".to_string(),
        };
        let interval = |interval_minutes| ScheduleKind::Interval { interval_minutes };

        for (kind, reason) in [
            (
                cron("0 9 * * * 2026"),
                "`2026` is not a valid day of the week",
            ),
            (cron("0 0 30 2 *"), "no upcoming fire times"),
            (interval(0), "at least 1 minute"),
        ] {
            for paused in [false, true] {
                let surface = schedule(true, paused, kind.clone()).surface();
                let error = surface.error.as_deref().unwrap_or_default();
                assert!(error.contains(reason), "{kind:?}: {error:?}");
                assert_eq!(surface.paused, paused);
                assert!(!surface.wants_countdown(), "{kind:?}");
            }
            assert_eq!(
                schedule(false, false, kind).surface(),
                ScheduleSurface::default()
            );
        }

        for kind in [cron("0 9 * * *"), interval(30)] {
            assert_eq!(schedule(true, false, kind).surface().error, None);
        }
    }
}

#[cfg(test)]
mod attach_provider_tests {
    use super::*;
    use crate::assistant::types::{AuthMode, ProviderConnection};

    fn connection(id: &str, enabled: bool) -> ProviderConnection {
        ProviderConnection {
            id: id.to_string(),
            name: format!("conn-{id}"),
            protocol_id: "claude-code".to_string(),
            provider_id: "claude-code".to_string(),
            auth_mode: AuthMode::SubscriptionLogin,
            base_url: None,
            secret_ref: format!("provider-connection::{id}"),
            model_id: String::new(),
            thinking_level: None,
            account_label: None,
            enabled,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    fn workspace() -> WorkspaceConfig {
        WorkspaceConfig::new("ws".to_string(), "Title".to_string(), 1, "mgr".to_string())
    }

    #[test]
    fn attaches_first_enabled_connection_to_manager() {
        let mut config = workspace();
        config.attach_default_provider(&[connection("a", true), connection("b", true)], 42);

        let manager = config.main_agent.as_ref().expect("main agent");
        assert_eq!(manager.provider_connection_ids, vec!["a".to_string()]);
        assert_eq!(manager.updated_at, 42);
    }

    #[test]
    fn skips_disabled_connections_and_picks_first_enabled() {
        let mut config = workspace();
        config.attach_default_provider(&[connection("a", false), connection("b", true)], 7);

        let manager = config.main_agent.as_ref().expect("main agent");
        assert_eq!(manager.provider_connection_ids, vec!["b".to_string()]);
    }

    #[test]
    fn touch_moves_updated_at_forward_within_one_millisecond_too() {
        let mut agent = WorkspaceAgent::new_manager("mgr".to_string(), 5);
        agent.touch(5);
        let first = agent.updated_at;
        agent.touch(5);
        assert!(agent.updated_at > first, "same millisecond");
        let second = agent.updated_at;
        agent.touch(1);
        assert!(agent.updated_at > second, "clock stepped back");
        agent.touch(100);
        assert_eq!(agent.updated_at, 100);
    }

    #[test]
    fn no_op_when_no_enabled_connections() {
        let mut config = workspace();
        config.attach_default_provider(&[connection("a", false)], 9);

        let manager = config.main_agent.as_ref().expect("main agent");
        assert!(manager.provider_connection_ids.is_empty());
    }

    #[test]
    fn new_agents_default_to_a_shell_because_the_shell_is_the_filesystem() {
        // Generic file operations run through `bash_exec`. A shell-off agent
        // therefore cannot read its own memory or write an artifact, so a
        // brand-new agent must not start there.
        let execution = default_agent_execution();
        assert_eq!(execution.shell.mode, ShellAccessMode::Restricted);
        assert_eq!(
            execution.shell.ask_first_command_prefixes,
            crate::config::types::default_ask_first_command_prefixes()
        );
        // Members stay off the network until the user opts in.
        assert!(!execution.web.enabled);
    }

    #[test]
    fn new_agents_get_the_keyring_where_the_bus_can_be_filtered_and_no_bus_otherwise() {
        let filtered = crate::assistant::sandbox::status().session_bus_filter_available;
        let expected = if filtered {
            crate::config::SandboxSessionBusConfig::KeyringOnly
        } else {
            crate::config::SandboxSessionBusConfig::Deny
        };
        assert_eq!(default_agent_execution().sandbox.session_bus, expected);
    }

    #[test]
    fn new_manager_defaults_to_restricted_shell_and_web_enabled() {
        let manager = WorkspaceAgent::new_manager("mgr".to_string(), 1);
        assert_eq!(manager.execution.shell.mode, ShellAccessMode::Restricted);
        assert!(manager.execution.web.enabled);
        assert_eq!(
            manager.execution.shell.ask_first_command_prefixes,
            crate::config::types::default_ask_first_command_prefixes()
        );
        let here = crate::config::types::allowlist_available_here();
        assert_eq!(
            manager.execution.sandbox.network_access,
            crate::config::types::network_access_from_legacy(None, here)
        );
        assert_eq!(
            default_agent_execution().sandbox.network_access,
            manager.execution.sandbox.network_access
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            manager.execution.sandbox.network_access.mode,
            crate::config::NetworkMode::Allowlist
        );
    }

    #[test]
    fn a_config_saved_before_network_access_migrates_and_saves_both_keys() {
        let mut config =
            WorkspaceConfig::new("ws".to_string(), "T".to_string(), 1, "main".to_string());
        config.assignments.push(WorkspaceAssignment {
            id: "assign-1".to_string(),
            agent_definition_id: "def-1".to_string(),
            enabled: true,
            context: String::new(),
            filesystem_grants: Vec::new(),
            created_at: 3,
            updated_at: 4,
        });
        let mut legacy = serde_json::to_value(&config).unwrap();
        crate::config::types::to_pre_network_access_json(&mut legacy, "disabled");
        assert!(!legacy.to_string().contains("networkAccess"));

        let loaded: WorkspaceConfig = serde_json::from_value(legacy).unwrap();
        let main = loaded.main_agent.as_ref().expect("the Main survives");
        let policy = &main.execution.sandbox.network_access;
        assert_eq!(policy.mode, crate::config::NetworkMode::Off);
        assert_eq!(
            policy.allow_domains.len(),
            crate::assistant::network::default_lists::DEFAULT_ALLOW_DOMAINS.len()
        );
        assert_eq!(loaded.assignments.len(), 1);

        let saved = serde_json::to_value(&loaded).unwrap();
        let sandbox = &saved["mainAgent"]["execution"]["sandbox"];
        assert_eq!(sandbox["network"], "disabled");
        assert_eq!(sandbox["networkAccess"]["mode"], "off");
        assert_eq!(saved["assignments"][0]["id"], "assign-1");
    }

    // -------------------------------------------------------------------
    // update(): atomic read-modify-write
    // -------------------------------------------------------------------

    #[test]
    fn load_drops_legacy_name_only_mcp_refs() {
        // Legacy configs stored MCP refs as { "name": ... }. Per the
        // migration policy those refs are dropped on load (users re-attach
        // the server); id-based refs survive untouched.
        let tmp = tempfile::tempdir().unwrap();
        let config = workspace();
        save(tmp.path(), &config).unwrap();

        let path = config_path(tmp.path());
        let mut raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // Legacy workspace-level key: serde ignores it and the next save
        // drops it — parsing must not fail.
        raw["disabledMcpServers"] = serde_json::json!([{ "id": "srv-1" }]);
        raw["mainAgent"]["selectedMcpServers"] = serde_json::json!([
            { "name": "legacy-by-name" },
            { "id": "srv-2" },
            { "id": "srv-3", "disabled": true }
        ]);
        fs::write(&path, serde_json::to_string(&raw).unwrap()).unwrap();

        let loaded = load(tmp.path()).unwrap();
        assert_eq!(
            loaded.main_agent.expect("main agent").selected_mcp_servers,
            vec![
                McpRef {
                    id: "srv-2".to_string(),
                    disabled: false
                },
                McpRef {
                    id: "srv-3".to_string(),
                    disabled: true
                }
            ]
        );
    }

    #[test]
    fn mcp_ref_disabled_flag_round_trips_and_defaults_off() {
        // `disabled: false` must not serialize (the absent key means
        // enabled); `disabled: true` must round-trip.
        let enabled = McpRef {
            id: "srv-a".to_string(),
            disabled: false,
        };
        assert!(serde_json::to_value(&enabled)
            .unwrap()
            .get("disabled")
            .is_none());

        let disabled = McpRef {
            id: "srv-b".to_string(),
            disabled: true,
        };
        let json = serde_json::to_value(&disabled).unwrap();
        assert_eq!(json["disabled"], serde_json::json!(true));
        let back: McpRef = serde_json::from_value(json).unwrap();
        assert!(back.disabled);

        let absent: McpRef = serde_json::from_value(serde_json::json!({ "id": "srv-c" })).unwrap();
        assert!(!absent.disabled);
    }

    #[test]
    fn enabled_and_disabled_mcp_ids_partition_refs() {
        let refs = vec![
            McpRef {
                id: "srv-a".to_string(),
                disabled: false,
            },
            McpRef {
                id: "srv-b".to_string(),
                disabled: true,
            },
        ];
        assert_eq!(enabled_mcp_ids(&refs), vec!["srv-a".to_string()]);
        assert_eq!(disabled_mcp_ids(&refs), vec!["srv-b".to_string()]);
        assert_eq!(
            refs_to_mcp_ids(&refs),
            vec!["srv-a".to_string(), "srv-b".to_string()]
        );
    }

    #[test]
    fn merge_mcp_selection_preserves_disabled_flags() {
        let previous = vec![
            McpRef {
                id: "srv-a".to_string(),
                disabled: false,
            },
            McpRef {
                id: "srv-b".to_string(),
                disabled: true,
            },
        ];
        // srv-b stays attached (its toggle survives), srv-c is newly
        // attached (enabled), srv-a is unchecked (dropped with its flag).
        let merged = merge_mcp_selection(&previous, &["srv-b".to_string(), "srv-c".to_string()]);
        assert_eq!(
            merged,
            vec![
                McpRef {
                    id: "srv-b".to_string(),
                    disabled: true
                },
                McpRef {
                    id: "srv-c".to_string(),
                    disabled: false
                }
            ]
        );
    }

    #[test]
    fn update_persists_mutation_and_returns_saved_config() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();

        let (value, config) = update(
            tmp.path(),
            |config| {
                config.schedule.next_run_at_unix_ms = Some(123);
                Ok("done")
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(value, "done");
        assert_eq!(config.schedule.next_run_at_unix_ms, Some(123));
        let on_disk = load(tmp.path()).unwrap();
        assert_eq!(on_disk.schedule.next_run_at_unix_ms, Some(123));
    }

    #[test]
    fn update_err_closure_aborts_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();

        let result = update(
            tmp.path(),
            |config| {
                config.title = "clobbered".to_string();
                Err::<(), _>("validation failed".to_string())
            },
            |_| Ok(()),
        );

        assert_eq!(result.unwrap_err(), "validation failed");
        assert_eq!(load(tmp.path()).unwrap().title, "Title");
    }

    /// Regression test for the lost-update race: the runner's
    /// run-completion persist (writes `next_run_at_unix_ms`) overlapped
    /// with `workspace_mark_opened` (writes `last_opened_at`); whichever
    /// bare load→save finished last erased the other's field. With
    /// `update()` both mutations must survive regardless of interleaving.
    #[test]
    fn update_concurrent_writers_lose_no_fields() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();
        let root = tmp.path().to_path_buf();

        let runner = {
            let root = root.clone();
            std::thread::spawn(move || {
                update(
                    &root,
                    |config| {
                        config.schedule.next_run_at_unix_ms = Some(999);
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
            })
        };
        let opener = {
            let root = root.clone();
            std::thread::spawn(move || {
                update(
                    &root,
                    |config| {
                        config.last_opened_at = 555;
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
            })
        };
        runner.join().unwrap();
        opener.join().unwrap();

        let on_disk = load(&root).unwrap();
        assert_eq!(on_disk.schedule.next_run_at_unix_ms, Some(999));
        assert_eq!(on_disk.last_opened_at, 555);
    }

    /// `starredAt` must default to 0 (unstarred) for configs written before
    /// the field existed, and survive an `update` roundtrip once set.
    #[test]
    fn starred_at_defaults_to_zero_and_roundtrips() {
        // Legacy config JSON without the field deserializes as unstarred.
        let mut legacy = serde_json::to_value(workspace()).unwrap();
        legacy.as_object_mut().unwrap().remove("starredAt");
        let parsed: WorkspaceConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.starred_at, 0);

        // Set-then-load roundtrip through the atomic updater.
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();
        update(
            tmp.path(),
            |config| {
                config.starred_at = 1234;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(load(tmp.path()).unwrap().starred_at, 1234);
    }

    /// `on_saved` is the index-refresh hook: it must observe exactly what was
    /// written, and it must run only after a successful save.
    #[test]
    fn on_saved_observes_the_written_config() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();

        let mut observed = None;
        update(
            tmp.path(),
            |config| {
                config.title = "Renamed".to_string();
                Ok(())
            },
            |config| {
                observed = Some(config.title.clone());
                // The save is already durable when the hook runs.
                assert_eq!(load(tmp.path()).unwrap().title, "Renamed");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(observed.as_deref(), Some("Renamed"));
    }

    #[test]
    fn on_saved_is_skipped_when_the_mutation_aborts() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();

        let mut hook_ran = false;
        let result = update(
            tmp.path(),
            |_| Err::<(), _>("nope".to_string()),
            |_| {
                hook_ran = true;
                Ok(())
            },
        );

        assert_eq!(result.unwrap_err(), "nope");
        assert!(!hook_ran, "no save, no hook");
    }

    /// The whole point of the hook: it runs BEFORE the update lock is
    /// released, so whatever it publishes (the in-memory workspace index)
    /// cannot be overtaken by a later writer's publish. Verified by holding
    /// the hook open and checking that a second writer cannot get through.
    #[test]
    fn on_saved_runs_before_the_update_lock_is_released() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();
        let root = tmp.path().to_path_buf();

        let at_the_door = Arc::new(Barrier::new(2));
        let contender_finished = Arc::new(AtomicBool::new(false));

        let contender = {
            let root = root.clone();
            let at_the_door = Arc::clone(&at_the_door);
            let finished = Arc::clone(&contender_finished);
            std::thread::spawn(move || {
                at_the_door.wait();
                update(
                    &root,
                    |config| {
                        config.last_opened_at = 777;
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
                finished.store(true, Ordering::SeqCst);
            })
        };

        update(
            tmp.path(),
            |config| {
                config.starred_at = 42;
                Ok(())
            },
            |_| {
                // Release the contender, then give it far longer than a config
                // save takes to complete. It must still be blocked.
                at_the_door.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
                assert!(
                    !contender_finished.load(Ordering::SeqCst),
                    "a second update completed while on_saved was running: \
                     the hook no longer runs under the update lock"
                );
                Ok(())
            },
        )
        .unwrap();

        contender.join().unwrap();
        let on_disk = load(&root).unwrap();
        assert_eq!(on_disk.starred_at, 42, "the first writer's field survives");
        assert_eq!(on_disk.last_opened_at, 777, "so does the contender's");
    }

    /// A failing hook surfaces as an error even though the config is already
    /// on disk — callers must not read the failure as "nothing was written".
    #[test]
    fn on_saved_error_propagates_after_a_successful_save() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), &workspace()).unwrap();

        let result = update(
            tmp.path(),
            |config| {
                config.title = "Renamed".to_string();
                Ok(())
            },
            |_| Err("index lock poisoned".to_string()),
        );

        assert_eq!(result.unwrap_err(), "index lock poisoned");
        assert_eq!(load(tmp.path()).unwrap().title, "Renamed");
    }
}

#[cfg(test)]
mod main_agent_recovery_tests {
    //! The one migration this feature performs: a config written before the
    //! agent library has its Main recovered, and nothing else.

    use super::*;

    fn legacy_config(main_id: &str, extra_agents: serde_json::Value) -> serde_json::Value {
        let mut agents = vec![serde_json::json!({
            "id": main_id,
            "name": "Manager",
            "description": "legacy instructions",
            "enabled": true,
            "selectedSkills": [],
            "selectedMcpServers": [{ "id": "srv-1" }],
            "providerConnectionIds": ["conn-1"],
            "execution": { "shell": { "mode": "full" } },
            "createdAt": 5,
            "updatedAt": 6
        })];
        if let serde_json::Value::Array(extra) = extra_agents {
            agents.extend(extra);
        }
        serde_json::json!({
            "version": 1,
            "id": "ws",
            "title": "Legacy",
            "createdAt": 1,
            "updatedAt": 2,
            "defaultAgentId": main_id,
            "agents": agents,
        })
    }

    fn parse(value: serde_json::Value) -> WorkspaceConfig {
        serde_json::from_value(value).expect("workspace config parses")
    }

    #[test]
    fn recovers_exactly_the_agent_the_legacy_default_pointer_selected() {
        let config = parse(legacy_config(
            "main-1",
            serde_json::json!([{
                "id": "mate-1",
                "name": "Reviewer",
                "description": "",
                "enabled": true,
                "createdAt": 1,
                "updatedAt": 1
            }]),
        ));

        let main = config.main_agent.expect("recovered main");
        assert_eq!(
            main.id, "main-1",
            "the Main keeps its id, so history resolves"
        );
        assert_eq!(main.description, "legacy instructions");
        assert_eq!(main.execution.shell.mode, ShellAccessMode::Full);
        assert_eq!(main.provider_connection_ids, vec!["conn-1".to_string()]);
        assert!(
            config.assignments.is_empty(),
            "legacy teammates are not turned into assignments"
        );
    }

    #[test]
    fn a_malformed_legacy_teammate_does_not_block_main_recovery() {
        let config = parse(legacy_config(
            "main-1",
            serde_json::json!([{ "id": "mate-1", "name": 42 }]),
        ));
        assert_eq!(config.main_agent.expect("recovered main").id, "main-1");
    }

    #[test]
    fn an_explicit_null_main_stays_unconfigured() {
        let mut value = legacy_config("main-1", serde_json::json!([]));
        value["mainAgent"] = serde_json::Value::Null;
        let config = parse(value);
        assert!(
            config.main_agent.is_none(),
            "a deliberately cleared Main must never resurrect a legacy agent"
        );
    }

    #[test]
    fn a_present_main_wins_over_the_legacy_fields() {
        let mut value = legacy_config("main-1", serde_json::json!([]));
        value["mainAgent"] = serde_json::json!({
            "id": "new-main",
            "name": "Main",
            "description": "current",
            "enabled": true,
            "createdAt": 9,
            "updatedAt": 9
        });
        let config = parse(value);
        assert_eq!(config.main_agent.expect("main").id, "new-main");
    }

    #[test]
    fn an_unparsable_main_is_unconfigured_rather_than_falling_back() {
        let mut value = legacy_config("main-1", serde_json::json!([]));
        value["mainAgent"] = serde_json::json!({ "id": "broken", "name": 7 });
        let config = parse(value);
        assert!(config.main_agent.is_none());
    }

    #[test]
    fn an_absent_ambiguous_or_unmatched_selector_leaves_the_main_unconfigured() {
        let mut missing_selector = legacy_config("main-1", serde_json::json!([]));
        missing_selector["defaultAgentId"] = serde_json::json!("");
        assert!(parse(missing_selector).main_agent.is_none());

        let mut unmatched = legacy_config("main-1", serde_json::json!([]));
        unmatched["defaultAgentId"] = serde_json::json!("nobody");
        assert!(parse(unmatched).main_agent.is_none());

        let duplicated = legacy_config(
            "main-1",
            serde_json::json!([{
                "id": "main-1",
                "name": "Impostor",
                "description": "",
                "enabled": true,
                "createdAt": 1,
                "updatedAt": 1
            }]),
        );
        assert!(
            parse(duplicated).main_agent.is_none(),
            "two agents claiming the same id is not a recovery, it is a choice we must not make"
        );
    }

    #[test]
    fn saving_drops_the_legacy_fields_and_a_reload_cannot_resurrect_them() {
        let tmp = tempfile::tempdir().unwrap();
        let path = config_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            serde_json::to_string(&legacy_config(
                "main-1",
                serde_json::json!([{
                    "id": "mate-1",
                    "name": "Reviewer",
                    "description": "",
                    "enabled": true,
                    "createdAt": 1,
                    "updatedAt": 1
                }]),
            ))
            .unwrap(),
        )
        .unwrap();

        let mut config = load(tmp.path()).expect("legacy load");
        assert_eq!(config.main_agent.as_ref().expect("main").id, "main-1");

        save(tmp.path(), &config).expect("save");
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written.get("agents").is_none(), "the legacy list is gone");
        assert!(written.get("defaultAgentId").is_none());
        assert_eq!(written["mainAgent"]["id"], "main-1");

        // Clearing the Main and saving must stick across a reload.
        config.main_agent = None;
        save(tmp.path(), &config).expect("save cleared");
        assert!(load(tmp.path()).expect("reload").main_agent.is_none());
    }

    #[test]
    fn the_first_write_keeps_a_copy_of_the_pre_library_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = config_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = legacy_config(
            "main-1",
            serde_json::json!([{
                "id": "mate-1",
                "name": "Reviewer",
                "description": "review the API crate",
                "enabled": true,
                "createdAt": 1,
                "updatedAt": 1
            }]),
        );
        fs::write(&path, serde_json::to_string(&legacy).unwrap()).unwrap();

        // Opening a workspace is enough to rewrite the file; the teammate the
        // user is asked to re-create must still be readable afterwards.
        let config = load(tmp.path()).expect("load");
        save(tmp.path(), &config).expect("save");

        let backup = path.with_file_name(LEGACY_BACKUP_FILE);
        let kept: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&backup).expect("backup exists")).unwrap();
        assert_eq!(kept["agents"][1]["id"], "mate-1");
        assert_eq!(kept["agents"][1]["description"], "review the API crate");

        // A later save must not overwrite the copy with the already-migrated file.
        save(tmp.path(), &config).expect("second save");
        let still: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&backup).unwrap()).unwrap();
        assert_eq!(still["agents"][1]["id"], "mate-1");
    }

    #[test]
    fn a_year_wildcard_saved_before_seconds_is_never_read_as_seconds() {
        let every_15 = "*/15 * * * * *";
        let tmp = tempfile::tempdir().unwrap();
        let mut config =
            WorkspaceConfig::new("ws".to_string(), "T".to_string(), 1, "main".to_string());
        config.schedule.kind = ScheduleKind::Cron {
            expression: every_15.to_string(),
            timezone: "UTC".to_string(),
        };
        let expression = |config: &WorkspaceConfig| match &config.schedule.kind {
            ScheduleKind::Cron { expression, .. } => expression.clone(),
            other => panic!("expected Cron, got {other:?}"),
        };

        // Saved by this version, the first field is seconds and stays.
        save(tmp.path(), &config).unwrap();
        assert_eq!(expression(&load(tmp.path()).unwrap()), every_15);

        // The same text in a version 2 file means every 15 minutes, and
        // still does once this version has rewritten the file.
        let path = config_path(tmp.path());
        let saved = fs::read_to_string(&path).unwrap();
        let old = saved.replace("\"version\": 3", "\"version\": 2");
        assert_ne!(old, saved);
        fs::write(&path, old).unwrap();
        let upgraded = load(tmp.path()).unwrap();
        assert_eq!(expression(&upgraded), "*/15 * * * *");
        save(tmp.path(), &upgraded).unwrap();
        assert_eq!(expression(&load(tmp.path()).unwrap()), "*/15 * * * *");
    }

    #[test]
    fn a_config_without_a_version_is_upgraded_like_an_old_one() {
        let config = parse(serde_json::json!({
            "id": "ws",
            "title": "T",
            "createdAt": 1,
            "updatedAt": 1,
            "schedule": {
                "enabled": true,
                "kind": { "type": "cron", "expression": "*/15 * * * * *", "timezone": "UTC" }
            }
        }));
        let kind = ScheduleKind::Cron {
            expression: "*/15 * * * *".to_string(),
            timezone: "UTC".to_string(),
        };
        assert_eq!(config.schedule.kind, kind);
        assert_eq!(serde_json::to_value(&config).unwrap()["version"], 3);
    }

    #[test]
    fn a_config_without_legacy_agents_is_not_backed_up() {
        let tmp = tempfile::tempdir().unwrap();
        let config = WorkspaceConfig::new("ws".to_string(), "T".to_string(), 1, "main".to_string());
        save(tmp.path(), &config).unwrap();
        save(tmp.path(), &config).unwrap();

        assert!(!config_path(tmp.path())
            .with_file_name(LEGACY_BACKUP_FILE)
            .exists());
    }

    #[test]
    fn assignments_and_workspace_policy_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config =
            WorkspaceConfig::new("ws".to_string(), "T".to_string(), 1, "main".to_string());
        config.assignments.push(WorkspaceAssignment {
            id: "assign-1".to_string(),
            agent_definition_id: "def-1".to_string(),
            enabled: false,
            context: "review only".to_string(),
            filesystem_grants: vec![FilesystemPathGrant {
                path: "/srv/data".to_string(),
                access: FilesystemPathAccess::ReadWrite,
                origin: None,
            }],
            created_at: 3,
            updated_at: 4,
        });
        config.context = "house rules".to_string();
        config.filesystem_grants = vec![FilesystemPathGrant {
            path: "/opt/tools".to_string(),
            access: FilesystemPathAccess::ReadOnly,
            origin: None,
        }];
        save(tmp.path(), &config).unwrap();

        let loaded = load(tmp.path()).unwrap();
        assert_eq!(loaded.assignments.len(), 1);
        assert_eq!(loaded.assignments[0].agent_definition_id, "def-1");
        assert!(!loaded.assignments[0].enabled);
        assert_eq!(loaded.assignments[0].filesystem_grants[0].path, "/srv/data");
        assert_eq!(loaded.context, "house rules");
        assert_eq!(loaded.filesystem_grants[0].path, "/opt/tools");
        assert_eq!(loaded.main_agent_id(), "main");
    }

    #[test]
    fn a_stored_preferred_provider_key_loads_and_is_dropped_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let config = WorkspaceConfig::new("ws".to_string(), "T".to_string(), 1, "main".to_string());
        save(tmp.path(), &config).unwrap();
        let path = config_path(tmp.path());
        let mut raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        raw["preferredProviderConnectionId"] = serde_json::json!("conn-1");
        fs::write(&path, raw.to_string()).unwrap();

        let loaded = load(tmp.path()).unwrap();
        assert_eq!(loaded.main_agent_id(), "main");
        save(tmp.path(), &loaded).unwrap();

        let rewritten: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(rewritten.get("preferredProviderConnectionId").is_none());
    }
}

#[cfg(test)]
mod agent_face_tests {
    use super::*;

    #[test]
    fn agents_saved_before_faces_existed_still_load() {
        let json = r#"{"id":"a","name":"Old","description":"","enabled":true,"createdAt":1,"updatedAt":1}"#;
        let agent: WorkspaceAgent = serde_json::from_str(json).expect("legacy agent");
        assert_eq!(agent.avatar, None);
        // And the absent face is not written back as `null`.
        let out = serde_json::to_string(&agent).expect("serialize");
        assert!(!out.contains("avatar"), "{out}");
    }
}
