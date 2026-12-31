//! Agent Runner - Background task that executes agents.
//!
//! This module provides the background loop that:
//! 1. Checks the scheduler for ready agents when the next one is due
//! 2. Executes automations through the assistant runtime
//! 3. Handles completion and errors
//!
//! # Starting the Runner
//!
//! The runner is started during app initialization via `start_agent_runner()`.
//! It runs continuously in the background, checking for work at the next fire
//! time and at least every 5 seconds.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                      AGENT RUNNER                                │
//! │                                                                  │
//! │  loop {                                                          │
//! │      scheduler.next_ready()                                      │
//! │           │                                                      │
//! │           ▼ (if Some)                                            │
//! │      get definition + instance                                   │
//! │           │                                                      │
//! │           ▼                                                      │
//! │      dispatcher::run_to_end(...)                                 │
//! │           │                                                      │
//! │           ▼                                                      │
//! │      scheduler.complete_agent(success)                           │
//! │           │                                                      │
//! │           ▼                                                      │
//! │      sleep(until the next fire, at most MAX_CHECK_INTERVAL)      │
//! │  }                                                               │
//! └─────────────────────────────────────────────────────────────────┘
//! ```

use std::time::Duration;

use crate::agents::{SchedulerState, SharedScheduler};
use crate::assistant::dispatcher;
use crate::assistant::engine::{AssistantDeps, RunTurnInput};
use crate::assistant::events::{emit_event, AssistantUiEvent, RunSkipReason};
use crate::assistant::repository::{self, CreateRunParams};
use crate::assistant::runtime;
use crate::assistant::types::{
    AssistantRun, AssistantSession, ProviderConnection, RunStatus, RunTrigger,
};
use crate::config::{workspace_config, AgentConfig};
use crate::core::methods::Core;
use crate::db::DbPool;
use crate::AppState;

/// Loads a workspace-local agent from `<workspace>/.clai/config.json`.
///
/// Reads only `workspace_id`'s config, so another workspace's unreadable
/// config cannot stop this one's scheduled runs.
fn load_workspace_agent_as_config(
    state: &AppState,
    workspace_id: &str,
    id: &str,
) -> Result<Option<AgentConfig>, RunnerError> {
    let app_config = state
        .config_manager
        .lock()
        .map_err(|e| RunnerError::AssistantPersistence(format!("Lock error: {}", e)))?
        .get();
    let (config, roster) = state.resolve_workspace_roster(workspace_id).map_err(|e| {
        RunnerError::AssistantPersistence(format!("Failed to load workspace config: {}", e))
    })?;
    let Some(agent) = roster
        .iter()
        .map(|resolved| &resolved.agent)
        .find(|agent| agent.id == id)
    else {
        return Ok(None);
    };
    let created_at = chrono::DateTime::from_timestamp_millis(agent.created_at)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default();
    let updated_at = chrono::DateTime::from_timestamp_millis(agent.updated_at)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default();
    let is_manager = agent.id == config.main_agent_id();
    Ok(Some(AgentConfig {
        id: agent.id.clone(),
        workspace_id: config.id,
        name: agent.name.clone(),
        description: agent.description.clone(),
        // Schedule is workspace-level. Only the default (manager)
        // agent inherits the workspace schedule; sub-agents never
        // run on their own schedule.
        schedule_enabled: is_manager && config.schedule.enabled,
        schedule_kind: if is_manager {
            config.schedule.kind.clone()
        } else {
            crate::config::workspace_config::ScheduleKind::default()
        },
        enabled: agent.enabled,
        provider_connection_ids: agent.provider_connection_ids.clone(),
        selected_skill_ids: workspace_config::refs_to_skill_ids(
            &app_config,
            &agent.selected_skills,
        ),
        created_at,
        updated_at,
    }))
}

// =============================================================================
// Configuration
// =============================================================================

/// The longest wait between checks for ready agents. The runner sleeps until
/// the next fire, but "Run now", schedule edits, clock changes and system
/// suspend don't wake it, so this bounds how late it notices them.
const MAX_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// How long a scheduled fire that failed to start (no enabled provider,
/// config or DB error, ...) waits before it is retried.
const START_FAILURE_RETRY_MS: i64 = 5 * 60 * 1000;

// =============================================================================
// Runner
// =============================================================================

/// Starts the agent runner background task.
///
/// This spawns a tokio task that runs indefinitely, executing each agent
/// when it is due.
///
/// # Arguments
///
/// * `core` - The state, and the host that gets the runs' events and requests
/// * `scheduler` - The shared agent scheduler
///
/// # Returns
///
/// A handle to the spawned task (can be used to abort if needed).
pub fn start_agent_runner(core: Core, scheduler: SharedScheduler) {
    tracing::info!(
        max_check_interval_secs = MAX_CHECK_INTERVAL.as_secs(),
        "Starting agent runner"
    );

    // Use Tauri's async runtime to spawn the background task
    tauri::async_runtime::spawn(async move {
        tracing::info!("Agent runner background task started");
        // Sleep first to avoid running immediately on startup
        tokio::time::sleep(MAX_CHECK_INTERVAL).await;
        loop {
            tracing::debug!("Checking for ready agents...");

            // Check for and run agents
            if let Err(e) = run_next_agent(&core, &scheduler).await {
                tracing::error!(error = %e, "Agent runner error");
            }

            let next_due_ms = scheduler.lock().await.next_due_ms();
            let now_ms = chrono::Utc::now().timestamp_millis();
            tokio::time::sleep(delay_until_next_check(next_due_ms, now_ms)).await;
        }
    });
}

/// How long to sleep before the next check: until `next_due_ms`, but never
/// longer than [`MAX_CHECK_INTERVAL`].
fn delay_until_next_check(next_due_ms: Option<i64>, now_ms: i64) -> Duration {
    next_due_ms.map_or(MAX_CHECK_INTERVAL, |due| {
        Duration::from_millis(due.saturating_sub(now_ms).max(0) as u64).min(MAX_CHECK_INTERVAL)
    })
}

/// Checks for and runs the next ready agent.
///
/// This is called by the runner loop at each check. It:
/// 1. Checks if the scheduler is paused
/// 2. Gets the next ready agent (if any)
/// 3. Executes the agent
/// 4. Marks it complete
async fn run_next_agent(core: &Core, scheduler: &SharedScheduler) -> Result<(), RunnerError> {
    let Some(instance_id) = claim_next_instance(scheduler).await else {
        tracing::debug!("No agents ready");
        return Ok(());
    };
    release_slot_on_error(
        scheduler,
        &instance_id,
        run_claimed_instance(core, scheduler, &instance_id),
    )
    .await
}

/// Claims the next ready instance, marking it running in the scheduler.
async fn claim_next_instance(scheduler: &SharedScheduler) -> Option<String> {
    let mut sched = scheduler.lock().await;

    let instance_count = sched.instance_count();
    let state = sched.state();
    let running_agent = sched.running_instance();
    tracing::debug!(
        instance_count,
        scheduler_state = ?state,
        running_agent = ?running_agent,
        "Scheduler status"
    );

    if matches!(state, SchedulerState::Paused { .. }) {
        tracing::debug!("Scheduler is paused");
        return None;
    }

    sched.next_ready()
}

/// Awaits `body` for a claimed instance and, if it fails while the instance
/// still holds the scheduler's single running slot, releases the slot with a
/// retry after [`START_FAILURE_RETRY_MS`]. Without this an early error left
/// the instance marked running, blocking every later scheduled run. A missing
/// agent is retried too rather than removed: a failed workspace delete
/// restores the workspace and expects its scheduler entries intact, while a
/// successful delete removes them itself. The error is returned unchanged for
/// the runner loop to log.
async fn release_slot_on_error(
    scheduler: &SharedScheduler,
    instance_id: &str,
    body: impl std::future::Future<Output = Result<(), RunnerError>>,
) -> Result<(), RunnerError> {
    let result = body.await;
    if result.is_err() {
        let mut sched = scheduler.lock().await;
        if sched.running_instance().map(String::as_str) == Some(instance_id) {
            let retry_at = chrono::Utc::now().timestamp_millis() + START_FAILURE_RETRY_MS;
            sched.complete_agent(instance_id, false, retry_at);
        }
    }
    result
}

/// Runs an instance already claimed by [`claim_next_instance`]. Every `Ok`
/// path releases the scheduler slot itself; errors are released by
/// [`release_slot_on_error`].
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 85 against a budget of 25"
)]
async fn run_claimed_instance(
    core: &Core,
    scheduler: &SharedScheduler,
    instance_id: &str,
) -> Result<(), RunnerError> {
    let state = &core.state;

    tracing::info!(instance_id = %instance_id, "Running agent");

    // Get the instance details
    let (workspace_id, agent_id) = {
        let sched = scheduler.lock().await;
        let instance = sched
            .get_instance(instance_id)
            .ok_or_else(|| RunnerError::InstanceNotFound(instance_id.to_string()))?;

        (instance.workspace_id.clone(), instance.agent_id.clone())
    };

    tracing::debug!(agent_id = %agent_id, "Got agent instance");

    let agent_config = load_workspace_agent_as_config(state, &workspace_id, &agent_id)?
        .ok_or_else(|| RunnerError::AgentNotFound(agent_id.clone()))?;
    let workspace_pool = state
        .workspace_db(&agent_config.workspace_id)
        .await
        .map_err(RunnerError::AssistantPersistence)?;

    // Check if the automation is still enabled.
    if !agent_config.enabled {
        tracing::info!(
            agent_id = %agent_id,
            "Automation is no longer enabled, removing instance"
        );

        // Remove the instance from scheduler
        {
            let mut sched = scheduler.lock().await;
            sched.remove_instance(instance_id);
        }

        return Ok(());
    }

    tracing::debug!(agent_name = %agent_config.name, "Got agent config");

    let connection = resolve_agent_connection(state, &agent_config)?;

    let session = ensure_workspace_manager_session(core, &workspace_pool, &agent_config).await?;

    let manual = scheduler
        .lock()
        .await
        .get_instance(instance_id)
        .is_some_and(|instance| instance.manual_run_pending);
    let run = start_tick_run(
        &workspace_pool,
        &session,
        &connection,
        TickContext {
            instance_id,
            agent_id: &agent_id,
            manual,
        },
        |event| {
            let _ = emit_event(core.host.as_ref(), &workspace_id, &session, None, event);
        },
    )
    .await?;
    let ran = run.is_some();
    let result = match run {
        Some(run) => {
            run_scheduled_agent(
                core,
                &agent_config.workspace_id,
                &workspace_pool,
                &session,
                &connection,
                run,
            )
            .await
        }
        None => Ok(()),
    };

    // Mark agent complete
    let success = match &result {
        Ok(()) => {
            tracing::info!(instance_id = %instance_id, "Agent completed successfully");
            true
        }
        Err(e) => {
            tracing::error!(instance_id = %instance_id, error = %e, "Agent execution error");
            false
        }
    };
    complete_tick(state, instance_id, success, ran, &agent_config).await;

    Ok(())
}

/// Persists the completion, releases the scheduler slot and schedules the
/// next fire from the schedule as it is now, which may have been edited
/// during the run.
///
/// The scheduler stays locked from the config write to the in-memory one.
/// Edits write the config first and then apply it under the same lock, so an
/// edit is either seen here or applied after this.
async fn complete_tick(
    state: &AppState,
    instance_id: &str,
    success: bool,
    ran: bool,
    agent_config: &AgentConfig,
) {
    let mut sched = state.scheduler.lock().await;
    let next_run_at_unix_ms = persist_workspace_run_completion(state, agent_config, ran);
    // When we can't compute a next time, pass `i64::MAX` so the
    // scheduler parks the instance indefinitely. The user has to
    // fix the schedule via the UI before it ticks again.
    sched.complete_agent(
        instance_id,
        success,
        next_run_at_unix_ms.unwrap_or(i64::MAX),
    );

    // Log next run time
    if let Some(instance) = sched.get_instance(instance_id) {
        let seconds_until_next = instance.seconds_until_next_run();
        tracing::info!(
            instance_id = %instance_id,
            seconds_until_next,
            minutes_until_next = seconds_until_next / 60,
            "Scheduled next agent run"
        );
    }
}

/// The schedule's next fire after now. `None`, with a warning, when it cannot
/// compute one: not rescheduling a malformed schedule is safer than looping.
fn next_run_from_now(
    workspace_id: &str,
    schedule_kind: &workspace_config::ScheduleKind,
) -> Option<i64> {
    let now = chrono::Utc::now().timestamp_millis();
    crate::agents::schedule::compute_next_run_at(schedule_kind, now)
        .inspect_err(|e| {
            tracing::warn!(
                workspace_id = %workspace_id,
                error = %e,
                "Failed to compute next run time; agent will not be rescheduled"
            );
        })
        .ok()
}

/// Which scheduler tick [`start_tick_run`] is starting.
struct TickContext<'a> {
    instance_id: &'a str,
    agent_id: &'a str,
    /// A user-requested "Run now" rather than a scheduled fire.
    manual: bool,
}

/// Creates the tick's run, or skips the tick when the session already has an
/// active run: a busy tick is dropped, never queued or deferred, and the
/// schedule advances as usual. A skipped manual run is reported through
/// `emit` because a user is waiting on it.
async fn start_tick_run(
    pool: &DbPool,
    session: &AssistantSession,
    connection: &ProviderConnection,
    tick: TickContext<'_>,
    emit: impl FnOnce(AssistantUiEvent),
) -> Result<Option<AssistantRun>, RunnerError> {
    let run = repository::create_run_if_idle(
        pool,
        CreateRunParams {
            session_id: session.id.clone(),
            status: RunStatus::Queued,
            trigger: RunTrigger::Scheduled,
            connection_id: connection.id.clone(),
            protocol_id: connection.protocol_id.clone(),
            model_id: connection.model_id.clone(),
            error: None,
        },
    )
    .await
    .map_err(RunnerError::AssistantPersistence)?;
    if run.is_none() {
        let active_run_id = repository::active_run_id(pool, &session.id)
            .await
            .map_err(RunnerError::AssistantPersistence)?;
        tracing::info!(
            instance_id = tick.instance_id,
            agent_id = tick.agent_id,
            session_id = %session.id,
            manual = tick.manual,
            "session has an active run; skipping tick"
        );
        if tick.manual {
            emit(AssistantUiEvent::RunSkipped {
                reason: RunSkipReason::SessionBusy,
                active_run_id,
            });
        }
    }
    Ok(run)
}

/// Persist a run's completion to the workspace config: the next fire of the
/// stored schedule, so an app restart resumes it (`None` parks it), and
/// `last_run_completed_at` when the tick `ran`, which the workspace rail
/// compares against `last_opened_at` to show the "unread" indicator; a
/// skipped tick produced nothing to read. Refreshes the in-memory workspace
/// index so subsequent loads see both. Failed runs stamp completion too — a
/// failure the user hasn't seen is exactly the kind of activity the unread
/// marker exists for.
///
/// Returns the next fire. Best-effort: a failed save is logged and the next
/// successful tick writes the config again. The schedule loaded before the run
/// (`agent_config`) is used only when the stored one cannot be read.
fn persist_workspace_run_completion(
    state: &AppState,
    agent_config: &AgentConfig,
    ran: bool,
) -> Option<i64> {
    let workspace_id = &agent_config.workspace_id;
    let now = chrono::Utc::now().timestamp_millis();
    // Atomic RMW: `workspace_mark_opened` fires from the FE the moment a
    // run ends while the user is viewing the workspace, so a bare
    // load→save here raced it and the anchor written below could be
    // clobbered by the other writer's stale copy (the schedule then
    // re-fired on every app restart).
    let mut from_stored_schedule = None;
    let saved = state.update_workspace_config(workspace_id, |config| {
        let next_run_at_unix_ms = next_run_from_now(workspace_id, &config.schedule.kind);
        from_stored_schedule = Some(next_run_at_unix_ms);
        config.schedule.next_run_at_unix_ms = next_run_at_unix_ms;
        if ran {
            config.last_run_completed_at = now;
        }
        config.updated_at = now;
        Ok(())
    });
    if let Err(e) = saved {
        tracing::warn!(
            workspace_id = %workspace_id,
            error = %e,
            "Failed to persist run completion to workspace config"
        );
    }
    from_stored_schedule
        .unwrap_or_else(|| next_run_from_now(workspace_id, &agent_config.schedule_kind))
}

// =============================================================================
// Errors
// =============================================================================

/// Errors that can occur in the agent runner.
#[derive(Debug)]
pub enum RunnerError {
    /// Agent instance not found.
    InstanceNotFound(String),
    /// Agent config not found in ConfigManager.
    AgentNotFound(String),
    /// Failed to persist or load assistant runtime data.
    AssistantPersistence(String),
    /// Failed to create or restore an assistant session.
    AssistantSession(String),
    /// No usable provider connections are configured for the agent.
    NoProviderConfigured(String),
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunnerError::InstanceNotFound(id) => write!(f, "Agent instance not found: {}", id),
            RunnerError::AgentNotFound(id) => write!(f, "Agent config not found: {}", id),
            RunnerError::AssistantPersistence(msg) => {
                write!(f, "Assistant persistence failed: {}", msg)
            }
            RunnerError::AssistantSession(msg) => write!(f, "Assistant session failed: {}", msg),
            RunnerError::NoProviderConfigured(msg) => write!(f, "No provider configured: {}", msg),
        }
    }
}

impl std::error::Error for RunnerError {}

/// Find-or-create the canonical (workspace, manager) session for a
/// scheduled run.
///
/// This is the **same** session row that the workspace card-click path
/// resolves via `commands::workspace::find_workspace_session`, so the user
/// sees one continuous thread regardless of how a turn was triggered. The
/// agent's configuration is resolved when the run starts, so an existing row
/// is used as-is.
async fn ensure_workspace_manager_session(
    core: &Core,
    pool: &DbPool,
    agent_config: &crate::config::AgentConfig,
) -> Result<crate::assistant::types::AssistantSession, RunnerError> {
    let session = repository::find_or_create_manager_session(pool, &agent_config.id)
        .await
        .map_err(RunnerError::AssistantPersistence)?;

    emit_event(
        core.host.as_ref(),
        &agent_config.workspace_id,
        &session,
        None,
        AssistantUiEvent::SessionCreated {
            session: Box::new(session.clone()),
        },
    )
    .map_err(RunnerError::AssistantSession)?;

    Ok(session)
}

fn resolve_agent_connection(
    state: &AppState,
    agent_config: &AgentConfig,
) -> Result<ProviderConnection, RunnerError> {
    let all_connections = state
        .config_manager
        .lock()
        .map_err(|e| RunnerError::AssistantPersistence(format!("Lock error: {}", e)))?
        .get_provider_connections();

    let connection = crate::config::first_enabled_connection(
        &agent_config.provider_connection_ids,
        &all_connections,
    )
    .ok_or_else(|| RunnerError::NoProviderConfigured(agent_config.id.clone()))?;

    if agent_config.provider_connection_ids.first() != Some(&connection.id) {
        tracing::warn!(
            agent_id = %agent_config.id,
            connection_id = %connection.id,
            "First configured provider connection is disabled or missing; using the first enabled one"
        );
    }

    Ok(connection.clone())
}

async fn run_scheduled_agent(
    core: &Core,
    workspace_id: &str,
    pool: &DbPool,
    session: &AssistantSession,
    connection: &ProviderConnection,
    run: AssistantRun,
) -> Result<(), RunnerError> {
    let deps = AssistantDeps {
        workspace_id: workspace_id.to_string(),
        pool: pool.clone(),
        state: core.state.clone(),
        host: core.host.clone(),
    };

    tracing::info!(
        session_id = %session.id,
        connection_id = %connection.id,
        protocol_id = %connection.protocol_id,
        model_id = %connection.model_id,
        "Starting scheduled assistant run"
    );

    // Registered like every other run, so `assistant_cancel_run(workspace_id,
    // run.id)` and mid-run delivery reach it.
    let run_registration =
        runtime::register_run(runtime::LiveRunKey::new(workspace_id, &session.id), &run.id);
    let cancel_token = run_registration.token();
    let input = RunTurnInput {
        session_id: session.id.clone(),
        run_id: Some(run.id.clone()),
        trigger: RunTrigger::Scheduled,
        connection_id: connection.id.clone(),
        cancel_token,
    };
    let turn_error = dispatcher::run_to_end(&deps, input, None, None).await;
    drop(run_registration);

    match turn_error {
        None => Ok(()),
        Some(error) => {
            tracing::warn!(
                run_id = %run.id,
                connection_id = %connection.id,
                error = %error,
                "Scheduled assistant run failed"
            );
            Err(RunnerError::AssistantSession(error))
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::init::apply_workspace_schedule;
    use crate::config::workspace_config::{ScheduleKind, WorkspaceConfig, WorkspaceSchedule};

    #[test]
    fn test_runner_error_display() {
        let err = RunnerError::InstanceNotFound("test-id".to_string());
        assert!(err.to_string().contains("test-id"));

        let err = RunnerError::AgentNotFound("test-agent".to_string());
        assert!(err.to_string().contains("test-agent"));
    }

    #[test]
    fn no_provider_configured_error_names_agent() {
        let err = RunnerError::NoProviderConfigured("agent-1".to_string());
        let text = err.to_string();
        assert!(text.contains("No provider configured"));
        assert!(text.contains("agent-1"));
    }

    #[test]
    fn the_next_check_waits_for_the_next_fire_up_to_the_cap() {
        let now = 1_000_000;
        for (due, expected_ms) in [
            (Some(now + 1_200), 1_200),
            (Some(now + 60_000), 5_000),
            (Some(i64::MAX), 5_000),
            (None, 5_000),
            (Some(now), 0),
            (Some(0), 0),
        ] {
            assert_eq!(
                delay_until_next_check(due, now),
                Duration::from_millis(expected_ms),
                "{due:?}"
            );
        }
    }

    #[tokio::test]
    async fn failed_start_releases_scheduler_slot() {
        let scheduler = crate::agents::create_shared_scheduler();
        let instance_id = {
            let mut sched = scheduler.lock().await;
            sched.register_definition(crate::agents::AgentDefinition::new("agent-1", "Agent"));
            sched.create_instance("agent-1").unwrap()
        };

        let claimed = claim_next_instance(&scheduler).await;
        assert_eq!(claimed.as_deref(), Some(instance_id.as_str()));

        let result = release_slot_on_error(&scheduler, &instance_id, async {
            Err(RunnerError::NoProviderConfigured("agent-1".to_string()))
        })
        .await;
        assert!(matches!(result, Err(RunnerError::NoProviderConfigured(_))));

        let mut sched = scheduler.lock().await;
        assert!(!sched.is_running());
        let instance = sched.get_instance(&instance_id).unwrap();
        assert!(!instance.is_running);
        // Retried later, not hot-looped on every tick.
        assert!(instance.next_run_at.is_some());
        assert_eq!(sched.next_ready(), None);

        sched.set_instance_next_run_at(&instance_id, None);
        assert_eq!(sched.next_ready(), Some(instance_id));
    }

    #[tokio::test]
    async fn start_for_missing_agent_keeps_instance_for_retry() {
        let scheduler = crate::agents::create_shared_scheduler();
        let instance_id = {
            let mut sched = scheduler.lock().await;
            sched.register_definition(crate::agents::AgentDefinition::new("agent-1", "Agent"));
            sched.create_instance("agent-1").unwrap()
        };
        claim_next_instance(&scheduler).await;

        let result = release_slot_on_error(&scheduler, &instance_id, async {
            Err(RunnerError::AgentNotFound("agent-1".to_string()))
        })
        .await;
        assert!(matches!(result, Err(RunnerError::AgentNotFound(_))));

        let sched = scheduler.lock().await;
        assert!(!sched.is_running());
        let instance = sched.get_instance(&instance_id).unwrap();
        assert!(instance.next_run_at.is_some());
    }

    fn cron(expression: &str) -> ScheduleKind {
        ScheduleKind::Cron {
            expression: expression.into(),
            timezone: "UTC".into(),
        }
    }

    fn every_15_seconds() -> ScheduleKind {
        cron("*/15 * * * * *")
    }

    /// Workspace `ws`, whose Main `agent-1` has never run on `kind` and so is
    /// due now, saved on disk and registered in the state's scheduler.
    async fn scheduled_workspace(kind: ScheduleKind) -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("ws");
        let mut config = WorkspaceConfig::new("ws".into(), "ws".into(), 0, "agent-1".into());
        config.schedule.enabled = true;
        config.schedule.kind = kind;
        workspace_config::save(&root, &config).expect("seed workspace");
        let mut index = crate::workspace_index::WorkspaceIndex::default();
        index.insert_config(root, &config);
        let config_manager = crate::ConfigManager::new_for_tests(
            crate::config::AppConfig::default(),
            temp.path().join("config.json"),
        );
        let state = AppState::new_for_tests(config_manager, index).expect("app state");
        apply_workspace_schedule(&mut *state.scheduler.lock().await, &config);
        (temp, state)
    }

    fn agent_config(state: &AppState) -> AgentConfig {
        load_workspace_agent_as_config(state, "ws", "agent-1")
            .expect("config loads")
            .expect("agent resolves")
    }

    fn stored_config(state: &AppState) -> WorkspaceConfig {
        workspace_config::load(&state.workspace_root("ws").unwrap()).unwrap()
    }

    /// The next fire is computed when the run ends, so the fires that passed
    /// while it ran are skipped rather than queued.
    #[tokio::test]
    async fn completing_a_tick_waits_for_the_next_15_second_fire() {
        let (_temp, state) = scheduled_workspace(every_15_seconds()).await;
        // Due a minute ago: four fires have passed since.
        let due = chrono::Utc::now().timestamp_millis() - 60_000;
        state
            .scheduler
            .lock()
            .await
            .set_instance_next_run_at("agent-1", Some(due));
        let instance_id = claim_next_instance(&state.scheduler).await.expect("due");

        let before = chrono::Utc::now().timestamp_millis();
        complete_tick(&state, &instance_id, true, true, &agent_config(&state)).await;
        let after = chrono::Utc::now().timestamp_millis();

        let next = state.scheduler.lock().await.next_due_ms().expect("due");
        assert!(before < next && next <= after + 15_000);
        assert_eq!(next % 15_000, 0);
    }

    mod schedule_edits {
        use super::*;
        use crate::agents::scheduler::Scheduler;
        use crate::assistant::host_tests::TestHost;
        use crate::core::methods::tests::call;
        use futures::FutureExt;
        use serde_json::json;

        /// Weekly, on a day that is never within a day of now.
        fn weekly() -> ScheduleKind {
            use chrono::Datelike;
            let today = chrono::Utc::now().weekday().num_days_from_sunday();
            cron(&format!("0 9 * * {}", (today + 3) % 7))
        }

        /// Writes the config, then locks the scheduler to apply it; the commands lock it first.
        async fn edit(state: &AppState, change: impl FnOnce(&mut WorkspaceSchedule)) {
            let ((), config) = state
                .update_workspace_config("ws", |config| {
                    change(&mut config.schedule);
                    Ok(())
                })
                .unwrap();
            apply_workspace_schedule(&mut *state.scheduler.lock().await, &config);
        }

        async fn set_kind(state: &AppState, kind: ScheduleKind) {
            let now = chrono::Utc::now().timestamp_millis();
            let next = crate::agents::schedule::compute_next_run_at(&kind, now).unwrap();
            edit(state, |schedule| {
                schedule.enabled = true;
                schedule.kind = kind;
                schedule.next_run_at_unix_ms = Some(next);
            })
            .await;
        }

        async fn turn_off(state: &AppState) {
            edit(state, |schedule| {
                schedule.enabled = false;
                schedule.paused = false;
                schedule.next_run_at_unix_ms = None;
            })
            .await;
        }

        async fn set_paused(state: &AppState, paused: bool) {
            edit(state, |schedule| schedule.paused = paused).await;
        }

        fn core(state: &AppState) -> Core {
            Core {
                state: state.clone(),
                host: TestHost::without_user(),
            }
        }

        async fn next_due_ms(state: &AppState) -> Option<i64> {
            state.scheduler.lock().await.next_due_ms()
        }

        /// The next due time after an app restart.
        fn due_after_restart(state: &AppState) -> Option<i64> {
            let mut scheduler = Scheduler::new();
            apply_workspace_schedule(&mut scheduler, &stored_config(state));
            scheduler.next_due_ms()
        }

        #[tokio::test]
        async fn a_shorter_schedule_set_during_a_run_applies_when_it_ends() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            set_kind(&state, every_15_seconds()).await;

            let before = chrono::Utc::now().timestamp_millis();
            complete_tick(&state, &id, true, true, &agent).await;
            let latest = chrono::Utc::now().timestamp_millis() + 15_000;

            let next = next_due_ms(&state).await.expect("scheduled");
            assert!(before < next && next <= latest, "{next} > {latest}");
            assert_eq!(
                stored_config(&state).schedule.next_run_at_unix_ms,
                Some(next)
            );
            assert_eq!(due_after_restart(&state), Some(next));
        }

        #[tokio::test]
        async fn a_longer_interval_set_during_a_run_is_measured_from_its_end() {
            const FIVE_MINUTES_MS: i64 = 5 * 60_000;
            let (_temp, state) = scheduled_workspace(every_15_seconds()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            // Edited four minutes ago, so the edit stored a time a minute away.
            let stored = chrono::Utc::now().timestamp_millis() + 60_000;
            edit(&state, |schedule| {
                schedule.kind = ScheduleKind::Interval {
                    interval_minutes: 5,
                };
                schedule.next_run_at_unix_ms = Some(stored);
            })
            .await;

            let before = chrono::Utc::now().timestamp_millis();
            complete_tick(&state, &id, true, true, &agent).await;
            let after = chrono::Utc::now().timestamp_millis();

            let next = next_due_ms(&state).await.expect("scheduled");
            assert!((before..=after).contains(&(next - FIVE_MINUTES_MS)));
            assert_eq!(
                stored_config(&state).schedule.next_run_at_unix_ms,
                Some(next)
            );
        }

        /// A resume arrives as the run ends: both wait for the
        /// scheduler, which serves them in the order they asked.
        #[tokio::test]
        async fn a_resume_landing_as_a_run_ends_keeps_the_next_time_from_its_end() {
            let (_temp, state) = scheduled_workspace(ScheduleKind::Interval {
                interval_minutes: 30,
            })
            .await;
            let before = chrono::Utc::now().timestamp_millis();
            let fired_at = before - 60_000;
            edit(&state, |schedule| {
                schedule.next_run_at_unix_ms = Some(fired_at);
            })
            .await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            set_paused(&state, true).await;
            let core = core(&state);

            let held = state.scheduler.lock().await;
            let mut completion = Box::pin(complete_tick(&state, &id, true, true, &agent));
            assert!(completion.as_mut().now_or_never().is_none());
            let params = json!({ "workspaceId": "ws", "paused": false });
            let mut resume = Box::pin(call(&core, "workspace_set_schedule_paused", params));
            assert!(resume.as_mut().now_or_never().is_none());
            drop(held);
            completion.await;
            resume.await.unwrap();

            let stored = stored_config(&state).schedule.next_run_at_unix_ms;
            assert!(stored > Some(before));
            assert_eq!(next_due_ms(&state).await, stored, "live and stored");
        }

        #[tokio::test]
        async fn an_edit_is_saved_only_once_it_holds_the_scheduler() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            let core = core(&state);

            let held = state.scheduler.lock().await;
            let kind = json!({ "type": "interval", "intervalMinutes": 5 });
            let params = json!({ "workspaceId": "ws", "kind": kind });
            let mut edit = Box::pin(call(&core, "workspace_set_schedule", params));
            assert!(edit.as_mut().now_or_never().is_none());
            let stored = stored_config(&state).schedule.next_run_at_unix_ms;
            assert_eq!(stored, None, "saved before it holds the scheduler");
            drop(held);
            edit.await.unwrap();

            let stored = stored_config(&state).schedule.next_run_at_unix_ms;
            assert!(stored.is_some());
            assert_eq!(next_due_ms(&state).await, stored, "live and stored");
        }

        #[tokio::test]
        async fn a_pending_run_now_survives_edits_but_not_turning_the_schedule_off() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            assert!(state.scheduler.lock().await.force_ready("agent-1"));

            set_kind(&state, weekly()).await;
            assert_eq!(next_due_ms(&state).await, Some(0), "after an edit");
            set_paused(&state, true).await;
            assert_eq!(next_due_ms(&state).await, Some(0), "after a pause");
            set_paused(&state, false).await;
            let id = claim_next_instance(&state.scheduler)
                .await
                .expect("still due after a resume");
            assert!(
                state
                    .scheduler
                    .lock()
                    .await
                    .get_instance(&id)
                    .unwrap()
                    .manual_run_pending
            );
            complete_tick(&state, &id, true, true, &agent_config(&state)).await;
            assert!(next_due_ms(&state).await > Some(0), "automatic runs resume");

            assert!(state.scheduler.lock().await.force_ready("agent-1"));
            turn_off(&state).await;
            assert_eq!(state.scheduler.lock().await.instance_count(), 0);
            assert_eq!(claim_next_instance(&state.scheduler).await, None);
            set_kind(&state, weekly()).await;
            assert_eq!(claim_next_instance(&state.scheduler).await, None);
        }

        #[tokio::test]
        async fn a_run_in_progress_stays_running_through_edits() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);

            for off_first in [false, true] {
                if off_first {
                    turn_off(&state).await;
                }
                set_kind(&state, every_15_seconds()).await;
                let mut sched = state.scheduler.lock().await;
                assert_eq!(sched.running_instance(), Some(&id), "off: {off_first}");
                assert!(sched.get_instance(&id).unwrap().is_running);
                assert!(!sched.force_ready("agent-1"), "off: {off_first}");
            }

            complete_tick(&state, &id, true, true, &agent).await;
            let mut sched = state.scheduler.lock().await;
            assert!(!sched.is_running());
            assert!(sched.force_ready("agent-1"));
        }

        #[tokio::test]
        async fn turning_the_schedule_off_during_a_run_frees_the_slot_when_it_ends() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);

            turn_off(&state).await;
            assert_eq!(
                state.scheduler.lock().await.running_instance(),
                Some(&id),
                "still running until it ends"
            );
            complete_tick(&state, &id, true, true, &agent).await;

            let sched = state.scheduler.lock().await;
            assert!(!sched.is_running());
            assert_eq!(sched.instance_count(), 0);
        }

        #[tokio::test]
        async fn a_manual_run_on_a_paused_schedule_stays_paused_after_an_edit() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            set_paused(&state, true).await;
            assert!(state.scheduler.lock().await.force_ready("agent-1"));
            let id = claim_next_instance(&state.scheduler).await.expect("manual");
            let agent = agent_config(&state);

            set_kind(&state, every_15_seconds()).await;
            complete_tick(&state, &id, true, true, &agent).await;

            let latest = chrono::Utc::now().timestamp_millis() + 15_000;
            let sched = state.scheduler.lock().await;
            assert_eq!(sched.next_due_ms(), None, "still paused");
            let instance = sched.get_instance(&id).unwrap();
            assert!(!instance.manual_run_pending);
            assert!(!instance.enabled);
            assert!(instance.next_run_at.expect("scheduled") <= latest);
        }

        #[tokio::test]
        async fn an_unreadable_config_still_frees_the_slot_and_schedules() {
            let (_temp, state) = scheduled_workspace(every_15_seconds()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            let root = state.workspace_root("ws").unwrap();
            std::fs::write(workspace_config::config_path(&root), "not json").unwrap();

            let before = chrono::Utc::now().timestamp_millis();
            complete_tick(&state, &id, true, true, &agent).await;

            assert!(next_due_ms(&state).await.expect("scheduled") > before);
        }

        #[tokio::test]
        async fn a_failed_config_write_still_frees_the_slot_and_follows_the_edit() {
            let (_temp, state) = scheduled_workspace(weekly()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            set_kind(&state, every_15_seconds()).await;
            // A directory where the save creates its temporary file.
            let root = state.workspace_root("ws").unwrap();
            let config_path = workspace_config::config_path(&root);
            std::fs::create_dir(config_path.with_extension("json.tmp")).unwrap();

            let before = chrono::Utc::now().timestamp_millis();
            complete_tick(&state, &id, true, true, &agent).await;
            let latest = chrono::Utc::now().timestamp_millis() + 15_000;

            let next = next_due_ms(&state).await.expect("scheduled");
            assert!(before < next && next <= latest, "{next} > {latest}");
            let stored = stored_config(&state);
            assert_eq!(stored.last_run_completed_at, 0, "the write must fail");
        }

        #[tokio::test]
        async fn an_invalid_schedule_is_parked_when_the_run_ends() {
            let (_temp, state) = scheduled_workspace(every_15_seconds()).await;
            let id = claim_next_instance(&state.scheduler).await.expect("due");
            let agent = agent_config(&state);
            edit(&state, |schedule| schedule.kind = cron("not a cron")).await;

            complete_tick(&state, &id, true, true, &agent).await;

            assert_eq!(next_due_ms(&state).await, Some(i64::MAX));
            assert_eq!(stored_config(&state).schedule.next_run_at_unix_ms, None);
        }
    }

    // The scheduled agent is looked up in its own workspace only: another
    // workspace's unreadable config must not stop it from starting.
    #[test]
    fn scheduled_agent_resolves_despite_another_unreadable_workspace() {
        use crate::workspace_index::WorkspaceIndex;

        let temp = tempfile::tempdir().expect("temp dir");
        let parent = temp.path().join("workspaces");
        let mut index = WorkspaceIndex::default();
        let mut sched = crate::agents::scheduler::Scheduler::new();
        for (id, main, updated_at) in [
            ("ws-broken", "main-broken", 2_000),
            ("ws-ok", "main-ok", 1_000),
        ] {
            let root = parent.join(id);
            let mut config =
                WorkspaceConfig::new(id.to_string(), id.to_string(), updated_at, main.to_string());
            config.schedule.enabled = true;
            workspace_config::save(&root, &config).expect("seed workspace");
            index.insert_config(root, &config);
            apply_workspace_schedule(&mut sched, &config);
        }
        std::fs::write(
            workspace_config::config_path(&parent.join("ws-broken")),
            "{ not json",
        )
        .expect("corrupt config");
        let config_manager = crate::ConfigManager::new_for_tests(
            crate::config::AppConfig::default(),
            temp.path().join("config.json"),
        );
        let state = AppState::new_for_tests(config_manager, index).expect("app state");

        let instance = sched
            .get_instance(&crate::agents::types::AgentInstance::instance_id_for(
                "main-ok",
            ))
            .expect("healthy workspace is scheduled");
        let agent =
            load_workspace_agent_as_config(&state, &instance.workspace_id, &instance.agent_id)
                .expect("healthy workspace config loads")
                .expect("scheduled agent resolves");
        assert_eq!(agent.workspace_id, "ws-ok");
        assert!(agent.schedule_enabled);
    }

    /// A due schedule runs to its end with no Tauri app: the run and its
    /// answer are stored, the core's host gets the events, and the schedule
    /// advances.
    #[tokio::test]
    async fn a_due_schedule_runs_on_the_given_core() {
        use crate::assistant::host_tests::{core, done, provider, workspace_with_main};
        use crate::assistant::types::{ContentPart, MessageRole};

        let url = provider(|_| async { done() }).await;
        let (workspace, deps, host, session) = workspace_with_main("ws-tick", url).await;
        let mut config = workspace_config::load(workspace.path()).unwrap();
        config.schedule.enabled = true;
        config.schedule.kind = ScheduleKind::Interval {
            interval_minutes: 30,
        };
        workspace_config::save(workspace.path(), &config).unwrap();
        let scheduler = &deps.state.scheduler;
        apply_workspace_schedule(&mut *scheduler.lock().await, &config);
        let before = chrono::Utc::now().timestamp_millis();

        let core = core(&deps);
        let tick = run_next_agent(&core, scheduler);
        tokio::time::timeout(Duration::from_secs(30), tick)
            .await
            .expect("the tick ends")
            .unwrap();

        let run = repository::latest_run(&deps.pool, &session.id)
            .await
            .unwrap()
            .expect("the tick stores a run");
        assert_eq!(run.trigger, RunTrigger::Scheduled);
        assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);

        let messages = repository::list_messages(&deps.pool, &session.id)
            .await
            .unwrap();
        let answer = messages.last().expect("the answer is saved");
        assert_eq!(answer.role, MessageRole::Assistant);
        assert!(
            matches!(&answer.content[..], [ContentPart::Text { text }] if text == "done"),
            "{answer:?}"
        );

        let events = host.conversation();
        let published = |kind: &str| events.iter().find(|event| event["event"]["type"] == kind);
        assert!(published("session_created").is_some(), "{events:?}");
        for kind in ["run_started", "run_completed"] {
            let event = published(kind).unwrap_or_else(|| panic!("no {kind}: {events:?}"));
            assert_eq!(event["runId"], run.id);
        }

        let stored = workspace_config::load(workspace.path()).unwrap();
        let next_fire = stored.schedule.next_run_at_unix_ms;
        assert!(next_fire.unwrap() >= before + 30 * 60 * 1000);
        assert_eq!(scheduler.lock().await.next_due_ms(), next_fire);
    }

    mod busy_tick {
        use super::*;
        use crate::assistant::types::{AuthMode, SessionContext};
        use crate::db::test_support::workspace_pool;

        pub(super) fn connection() -> ProviderConnection {
            ProviderConnection {
                id: "conn".into(),
                name: "conn".into(),
                protocol_id: "openai".into(),
                provider_id: "openai".into(),
                auth_mode: AuthMode::DeveloperApiKey,
                base_url: None,
                secret_ref: String::new(),
                model_id: "model".into(),
                thinking_level: None,
                account_label: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                env: Vec::new(),
            }
        }

        /// A claimed tick of a manager session that already has an active run.
        async fn busy_tick(
            manual: bool,
        ) -> (
            [tempfile::TempDir; 2],
            DbPool,
            AssistantSession,
            AssistantRun,
            AppState,
            String,
        ) {
            let (tmp, pool) = workspace_pool().await;
            let session = repository::create_session(&pool, SessionContext::default())
                .await
                .unwrap();
            let active = repository::create_run(
                &pool,
                CreateRunParams {
                    session_id: session.id.clone(),
                    status: RunStatus::Running,
                    trigger: RunTrigger::SignalWake,
                    connection_id: "conn".into(),
                    protocol_id: "openai".into(),
                    model_id: "model".into(),
                    error: None,
                },
            )
            .await
            .unwrap();
            let (ws_tmp, state) = scheduled_workspace(ScheduleKind::Interval {
                interval_minutes: 30,
            })
            .await;
            let instance_id = {
                let mut scheduler = state.scheduler.lock().await;
                if manual {
                    scheduler.set_instance_enabled("agent-1", false);
                    assert!(scheduler.force_ready("agent-1"));
                }
                scheduler.next_ready().expect("due")
            };
            ([tmp, ws_tmp], pool, session, active, state, instance_id)
        }

        struct Skipped {
            _tmp: [tempfile::TempDir; 2],
            pool: DbPool,
            active: AssistantRun,
            scheduler: SharedScheduler,
            instance_id: String,
            events: Vec<AssistantUiEvent>,
        }

        /// Runs a busy tick through the runner's start and completion steps.
        async fn skip(manual: bool) -> Skipped {
            let (tmp, pool, session, active, state, instance_id) = busy_tick(manual).await;
            let mut events = Vec::new();
            let run = start_tick_run(
                &pool,
                &session,
                &connection(),
                TickContext {
                    instance_id: &instance_id,
                    agent_id: "agent-1",
                    manual,
                },
                |event| events.push(event),
            )
            .await
            .unwrap();
            assert!(run.is_none(), "a busy session must not get a second run");

            let before = chrono::Utc::now().timestamp_millis();
            complete_tick(&state, &instance_id, true, false, &agent_config(&state)).await;
            let config = stored_config(&state);
            assert!(
                config.schedule.next_run_at_unix_ms.unwrap() > before,
                "the schedule must advance past the skipped tick"
            );
            assert_eq!(config.last_run_completed_at, 0, "nothing new to read");
            Skipped {
                _tmp: tmp,
                pool,
                active,
                scheduler: state.scheduler.clone(),
                instance_id,
                events,
            }
        }

        async fn counts(pool: &DbPool) -> (i64, i64) {
            sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM assistant_runs), (SELECT COUNT(*) FROM session_signals)",
            )
            .fetch_one(pool)
            .await
            .unwrap()
        }

        #[tokio::test]
        async fn scheduled_tick_skipped_when_session_run_active() {
            let tick = skip(false).await;

            assert_eq!(counts(&tick.pool).await, (1, 0), "no second run, no signal");
            assert!(tick.events.is_empty(), "a scheduled skip emits nothing");
            let sched = tick.scheduler.lock().await;
            assert!(!sched.is_running());
            let instance = sched.get_instance(&tick.instance_id).unwrap();
            assert!(instance.seconds_until_next_run() > 0);
        }

        #[tokio::test]
        async fn manual_run_now_on_busy_session_skips_clears_flag_and_emits_run_skipped() {
            let tick = skip(true).await;

            assert_eq!(counts(&tick.pool).await, (1, 0), "no second run, no signal");
            assert!(matches!(
                tick.events.as_slice(),
                [AssistantUiEvent::RunSkipped {
                    reason: RunSkipReason::SessionBusy,
                    active_run_id: Some(id),
                }] if *id == tick.active.id
            ));
            let sched = tick.scheduler.lock().await;
            assert!(!sched.is_running());
            assert!(
                !sched
                    .get_instance(&tick.instance_id)
                    .unwrap()
                    .manual_run_pending
            );
        }
    }

    mod scheduled_turn_end {
        use super::busy_tick::connection;
        use super::*;
        use crate::assistant::dispatcher::{claim, end_turn, Kick};
        use crate::assistant::types::{ContentPart, SessionContext};
        use crate::db::test_support::{
            short_busy_pool, under_a_lock_past_every_budget, workspace_pool,
        };
        use tokio_util::sync::CancellationToken;

        const ENGINE_ERROR: &str =
            "persistence error: Failed to complete run: (code: 5) database is locked";

        #[tokio::test]
        async fn the_end_of_a_failed_scheduled_turn_outlasts_every_retry_budget() {
            let (tmp, pool) = workspace_pool().await;
            let session = repository::create_session(&pool, SessionContext::default())
                .await
                .unwrap();
            let run = start_tick_run(
                &pool,
                &session,
                &connection(),
                TickContext {
                    instance_id: "instance",
                    agent_id: "agent",
                    manual: false,
                },
                |event| panic!("an idle session does not skip: {event:?}"),
            )
            .await
            .unwrap()
            .expect("the session is idle");
            repository::update_run_status(&pool, &run.id, RunStatus::Running, None)
                .await
                .unwrap();
            let busy_pool = short_busy_pool(tmp.path()).await;

            let mut emitted = Vec::new();
            let finished = under_a_lock_past_every_budget(
                tmp.path(),
                &busy_pool,
                end_turn(
                    &busy_pool,
                    &run.id,
                    Some(ENGINE_ERROR),
                    &CancellationToken::new(),
                    None,
                    |event| emitted.push(event),
                ),
            )
            .await;

            assert!(finished.is_none(), "a scheduled run has no task cycle");
            assert!(matches!(
                emitted.as_slice(),
                [AssistantUiEvent::RunFailed { .. }]
            ));
            let stored = repository::get_run(&pool, &run.id).await.unwrap().unwrap();
            assert_eq!(stored.status, RunStatus::Failed);
            assert_eq!(stored.error.as_deref(), Some(ENGINE_ERROR));

            repository::create_user_message_with_content(
                &pool,
                session.id.clone(),
                vec![ContentPart::Text {
                    text: "next".into(),
                }],
                Some("conn"),
            )
            .await
            .unwrap();
            assert!(matches!(
                claim(&pool, "ws", &session.id, |_| Some(connection()))
                    .await
                    .unwrap(),
                Kick::Started { .. }
            ));
        }
    }
}
