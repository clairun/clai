//! Agent type definitions.
//!
//! These are the runtime types used by the scheduler and executor.

use serde::{Deserialize, Serialize};

// =============================================================================
// Agent Definition
// =============================================================================

/// Runtime definition of an agent.
///
/// This is the processed/compiled version of an AgentConfig from the
/// config file. It is used by the scheduler and executor. Note that
/// scheduling cadence is **not** carried on the definition — it lives on
/// `WorkspaceSchedule.kind` and is computed per-tick by
/// `agents::schedule::compute_next_run_at`. The definition is just the
/// identity + capability surface.
///
/// # Fields
///
/// - `id`: Unique identifier (UUID from config)
/// - `name`: Human-readable name for UI
/// - `description`: Description of what this agent does
/// - `required_tools`: Tool namespaces this agent needs (e.g., ["dashboard", "canvas"])
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDefinition {
    /// Unique identifier for this agent type.
    pub id: String,

    /// The workspace whose schedule fires this agent.
    #[serde(default)]
    pub workspace_id: String,

    /// Human-readable name.
    pub name: String,

    /// Description of what this agent does.
    #[serde(default)]
    pub description: String,

    /// List of tool namespaces this agent needs (e.g., ["dashboard", "canvas", "tabs"]).
    ///
    /// The executor will only expose tools from these namespaces to the AI.
    /// Available namespaces: "dashboard", "canvas", "tabs"
    #[serde(default)]
    pub required_tools: Vec<String>,
}

impl AgentDefinition {
    /// Creates a new agent definition.
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            workspace_id: String::new(),
            name: name.to_string(),
            description: String::new(),
            required_tools: vec![],
        }
    }

    /// Sets the owning workspace.
    pub fn with_workspace_id(mut self, workspace_id: &str) -> Self {
        self.workspace_id = workspace_id.to_string();
        self
    }

    /// Sets the description.
    pub fn with_description(mut self, description: &str) -> Self {
        self.description = description.to_string();
        self
    }

    /// Sets the required tools.
    pub fn with_tools(mut self, tools: Vec<&str>) -> Self {
        self.required_tools = tools.into_iter().map(String::from).collect();
        self
    }
}

// =============================================================================
// Agent Instance
// =============================================================================

/// A registered instance of an agent — the unit the runner claims, one per
/// agent definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInstance {
    /// Reference to the agent definition ID.
    pub agent_id: String,

    /// The definition's workspace, so deleting a workspace can remove its
    /// instances without reading its config.
    #[serde(default)]
    pub workspace_id: String,

    /// The scheduler key, which is the agent id. The scheduler is a
    /// `HashMap<String, AgentInstance>` and every lookup outside this module
    /// rebuilds the key, so a lookup that gets it wrong does not fail loudly —
    /// it silently finds no instance, which the UI renders as "no next run
    /// scheduled". Keeping the field (rather than reading `agent_id` at the
    /// call sites) is what lets that key change without touching them.
    pub instance_id: String,

    /// Whether the agent is currently running.
    #[serde(default)]
    pub is_running: bool,

    /// Whether this instance is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Marks a one-shot manual run requested via `force_ready`. Lets the
    /// runner pick up a *paused* instance for a single tick — the
    /// pause-vs-manual-run distinction the UI relies on. Cleared by
    /// `complete_agent` so the next tick falls back to the regular
    /// `enabled` gate. Not persisted: transient by nature.
    #[serde(skip)]
    pub manual_run_pending: bool,

    /// Conversation ID from the last run (for viewing history).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_conversation_id: Option<String>,

    /// When this agent should run next, in wall-clock Unix ms; `None` means
    /// now. Not an `Instant`: that clock stops while the system is suspended,
    /// which would delay the run by the length of the suspend. Not serialized.
    #[serde(skip)]
    pub next_run_at: Option<i64>,
}

fn default_true() -> bool {
    true
}

impl AgentInstance {
    /// The scheduler key of an instance. Callers rebuilding a key to look one
    /// up must go through here rather than re-spelling it; see `instance_id`.
    pub fn instance_id_for(agent_id: &str) -> String {
        agent_id.to_string()
    }

    /// Creates a new agent instance.
    pub fn new(definition: &AgentDefinition) -> Self {
        Self {
            agent_id: definition.id.clone(),
            workspace_id: definition.workspace_id.clone(),
            instance_id: Self::instance_id_for(&definition.id),
            is_running: false,
            enabled: true,
            manual_run_pending: false,
            last_conversation_id: None,
            next_run_at: None,
        }
    }

    /// Whether the runner may claim this agent once it is due. A paused
    /// instance (`!enabled`) is still picked up once if a manual run was
    /// queued via `force_ready` — that's how the Fleet "Run now" button
    /// works against paused schedules.
    pub fn is_claimable(&self) -> bool {
        (self.enabled || self.manual_run_pending) && !self.is_running
    }

    /// When this agent is due, in Unix ms. Without a `next_run_at` ("Run
    /// now", or a schedule that never ran) that is 0: before any fire time.
    pub fn due_ms(&self) -> i64 {
        self.next_run_at.unwrap_or(0)
    }

    /// Returns true if this agent is claimable and due at `now_ms` (Unix ms).
    pub fn is_ready(&self, now_ms: i64) -> bool {
        self.is_claimable() && self.due_ms() <= now_ms
    }

    /// Returns seconds until the next scheduled run (0 if ready now or no schedule).
    pub fn seconds_until_next_run(&self) -> u64 {
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.next_run_at
            .map_or(0, |due| due.saturating_sub(now_ms).max(0) as u64 / 1000)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_definition_creation() {
        let def = AgentDefinition::new("test-agent", "Test Agent")
            .with_description("A test agent")
            .with_tools(vec!["canvas", "tabs"]);

        assert_eq!(def.id, "test-agent");
        assert_eq!(def.name, "Test Agent");
        assert_eq!(def.required_tools, vec!["canvas", "tabs"]);
    }

    #[test]
    fn test_agent_instance_creation() {
        let def = AgentDefinition::new("test-agent", "Test Agent");
        let instance = AgentInstance::new(&def);

        assert_eq!(instance.agent_id, "test-agent");
        assert_eq!(instance.instance_id, "test-agent");
        assert!(!instance.is_running);
        assert!(instance.enabled);
    }

    #[test]
    fn instance_id_for_matches_the_key_an_instance_registers_under() {
        let def = AgentDefinition::new("mgr-1", "Manager");
        let registered = AgentInstance::new(&def);

        // `workspace_get_details` looks the manager's countdown up by this
        // key. If the two ever disagree the lookup misses silently and the
        // workspace reports no next run.
        assert_eq!(
            AgentInstance::instance_id_for("mgr-1"),
            registered.instance_id
        );
    }

    #[test]
    fn test_agent_instance_is_ready() {
        let def = AgentDefinition::new("test-agent", "Test Agent");
        let mut instance = AgentInstance::new(&def);
        let now = 1_000_000;

        // Initially ready (no next_run_at set)
        assert!(instance.is_ready(now));

        // Not ready when running
        instance.is_running = true;
        assert!(!instance.is_ready(now));
        instance.is_running = false;

        // Not ready when disabled
        instance.enabled = false;
        assert!(!instance.is_ready(now));
        instance.enabled = true;

        // Not ready until the scheduled millisecond, ready from then on
        instance.next_run_at = Some(now);
        assert!(!instance.is_ready(now - 1));
        assert!(instance.is_ready(now));
        assert!(instance.is_ready(now + 1));
    }
}
