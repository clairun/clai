//! `clai exec --workspace-id <uuid> < instruction.txt`: runs one instruction
//! in a workspace of a disposable profile with nobody attending, waits until
//! the workspace is quiet, prints one JSON line and exits. An internal
//! testing tool: the line and the exit codes are no public promise.
//!
//! `exec` has no time limit: a provider that never answers is waited for.
//! The caller bounds the time with SIGINT or SIGTERM: `exec` then stops the
//! workspace's tasks and runs, prints its line with `cancelled` and exits
//! with 130 or 143. A second signal, or SIGKILL, ends it with no line. The
//! caller also keeps stderr open, where the log goes, and makes the profile:
//! it is trusted, and the checks here catch mistakes, not a hostile one.
//!
//! Only what belongs to this command lives here: its input, the checks that
//! make a run disposable and unattended, and its result. The run itself is
//! the core's, as for the desktop.

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::assistant::auth::secrets::{self, CredentialStorageMode};
use crate::assistant::engine::AssistantDeps;
use crate::assistant::no_user_host::NoUserHost;
use crate::assistant::tools::workspace_tasks::final_assistant_text;
use crate::assistant::types::{AssistantSession, ContentPart, RunStatus, SessionContext};
use crate::assistant::{dispatcher, providers, quiet, repository, usage};
use crate::config::workspace_config;
use crate::{paths, startup, AppState};

const USAGE: &str = "usage: clai exec --workspace-id <uuid> < instruction.txt";
/// The longest instruction, in bytes.
const MAX_INSTRUCTION: u64 = 1024 * 1024;
/// How long stopping the workspace may take after a signal. What is still
/// running then dies with `exec`, and the next start of the profile closes
/// its rows, as after a crash.
const CLEANUP_LIMIT: Duration = Duration::from_secs(10);

/// The one line `exec` prints. Fields that do not exist are left out.
#[derive(Default, Serialize)]
struct Report {
    clai_version: &'static str,
    /// `completed`, `completed_with_warnings`, `failed`, `cancelled` or
    /// `not_started`.
    /// A success is the status of the session's last run: an earlier run of
    /// the session or a teammate's task may have failed.
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// The last run of the session, the one `final_text` comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    error: Option<Failure>,
    /// The last text of that run, which need not be a final answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    final_text: Option<String>,
    /// Every run of the workspace during this `exec`; `null` when not read.
    usage: Option<usage::Totals>,
    duration_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<String>,
    /// The exit code for the signal that stopped the instruction.
    #[serde(skip)]
    signal_exit: Option<i32>,
}

/// Why `exec` did not end well. The codes are a closed list:
///
/// - nothing was started, exit 2: `usage`, `clai_home_missing`,
///   `everyday_profile`, `profile_unusable`, `workspace_not_found`,
///   `workspace_outside_home`, `no_connection`, `connection_disabled`,
///   `cli_provider_unsupported`, `workspace_not_quiet`;
/// - the instruction was sent, exit 1: `run_failed`, `not_quiet` (work is
///   left that no run will do), `result_unreadable`;
/// - a signal stopped it, exit 130 or 143: `interrupted`.
#[derive(Debug, Serialize)]
struct Failure {
    code: &'static str,
    message: String,
}

fn failure(code: &'static str, message: impl Into<String>) -> Failure {
    Failure {
        code,
        message: message.into(),
    }
}

/// Runs the command and exits. `args` are the ones after `exec`.
pub fn run(args: &[OsString]) -> ! {
    startup::init_logging(std::io::stderr, "warn");
    let mut started = Instant::now();
    let mut report = Report::default();
    let result = tauri::async_runtime::block_on(exec(args, &mut started, &mut report));
    let code = match result {
        Ok(()) => 0,
        Err(error) => {
            report.error = Some(error);
            if let Some(code) = report.signal_exit {
                report.status = "cancelled";
                code
            // Without a session nothing was started.
            } else if report.session_id.is_some() {
                report.status = "failed";
                1
            } else {
                report.status = "not_started";
                2
            }
        }
    };
    report.clai_version = env!("CARGO_PKG_VERSION");
    report.duration_ms = started.elapsed().as_millis();
    let line = serde_json::to_string(&report).expect("the report is plain data");
    // A caller that closed stdout still gets the exit code.
    let _ = writeln!(std::io::stdout(), "{line}");
    std::process::exit(code);
}

async fn exec(
    args: &[OsString],
    started: &mut Instant,
    report: &mut Report,
) -> Result<(), Failure> {
    let workspace_id = match args {
        [flag, id] if flag == "--workspace-id" => id.to_str(),
        _ => None,
    };
    let workspace_id = workspace_id.ok_or_else(|| failure("usage", USAGE))?;
    let instruction = instruction(std::io::stdin())?;
    *started = Instant::now();
    report.workspace_id = Some(workspace_id.to_string());

    let home = isolated_home()?;
    let unusable = |error: String| failure("profile_unusable", error);
    secrets::without_keyring();
    let state = startup::load_state(Some(CredentialStorageMode::File)).map_err(unusable)?;
    startup::prepare_directories();

    let root = state.workspace_root(workspace_id).ok_or_else(|| {
        let message = format!("no workspace {workspace_id} in {}", home.display());
        failure("workspace_not_found", message)
    })?;
    if !root
        .canonicalize()
        .is_ok_and(|root| root.starts_with(&home))
    {
        let message = format!("{} is outside CLAI_HOME", root.display());
        return Err(failure("workspace_outside_home", message));
    }
    let (main_id, connection_id) = main_and_connection(&state, &root)?;

    let pool = state.workspace_db(workspace_id).await.map_err(unusable)?;
    report.database = Some(workspace_config::data_path(&root).display().to_string());
    let pending = quiet::pending_work(&pool).await.map_err(unusable)?;
    if !pending.is_empty() {
        let message = format!("the workspace has unfinished work: {pending:?}");
        return Err(failure("workspace_not_quiet", message));
    }
    let usage_before = usage::last_row(&pool).await.map_err(unusable)?;
    let context = SessionContext {
        automation_id: Some(main_id),
        ..SessionContext::default()
    };
    let session = repository::create_session(&pool, context)
        .await
        .map_err(unusable)?;
    report.session_id = Some(session.id.clone());
    let deps = AssistantDeps {
        workspace_id: workspace_id.to_string(),
        pool,
        state,
        host: Arc::new(NoUserHost),
    };
    run_instruction(
        &deps,
        &session,
        instruction,
        &connection_id,
        usage_before,
        report,
    )
    .await
}

/// Sends the instruction over the connection, waits until the workspace is
/// quiet and fills `report` from the database, with the usage saved after
/// the row `usage_before`. `Ok` when the session's last run completed.
async fn run_instruction(
    deps: &AssistantDeps,
    session: &AssistantSession,
    instruction: String,
    connection_id: &str,
    usage_before: i64,
    report: &mut Report,
) -> Result<(), Failure> {
    let pool = &deps.pool;
    let unreadable = |error: String| failure("result_unreadable", error);
    let content = vec![ContentPart::Text { text: instruction }];
    // From here a signal is answered by stopping, not by dying.
    let listen = |kind| signal(kind).expect("the runtime listens for signals");
    let mut signals = [
        listen(SignalKind::interrupt()),
        listen(SignalKind::terminate()),
    ];
    let sent = dispatcher::send_message(deps, session, content, connection_id).await;
    let left = tokio::select! {
        left = quiet::run_until_quiet(&deps.workspace_id, pool) => left,
        code = signalled(&mut signals) => {
            report.signal_exit = Some(code);
            tokio::select! {
                _ = tokio::time::timeout(CLEANUP_LIMIT, stop_until_quiet(deps)) => {}
                // A second signal: at once, with no line.
                code = signalled(&mut signals) => std::process::exit(code),
            }
            quiet::pending_work(pool).await
        }
    };
    // The rows of the last run may still be queued.
    usage::drain(pool).await;

    let run = repository::latest_run(pool, &session.id)
        .await
        .map_err(unreadable)?;
    if let Some(run) = &run {
        report.run_id = Some(run.id.clone());
        report.final_text = repository::last_completed_assistant_text(pool, &session.id)
            .await
            .map_err(unreadable)?
            .filter(|(_, run_id)| run_id.as_deref() == Some(run.id.as_str()))
            .and_then(|(message, _)| final_assistant_text(&[message]));
    }
    let totals = usage::totals_after(pool, usage_before).await;
    report.usage = Some(totals.map_err(unreadable)?);

    if report.signal_exit.is_some() {
        return Err(failure("interrupted", "stopped by a signal"));
    }
    sent.map_err(|error| failure("run_failed", error))?;
    let left = left.map_err(unreadable)?;
    if !left.is_empty() {
        let message = format!("work is left that no run will do: {left:?}");
        return Err(failure("not_quiet", message));
    }
    let Some(run) = run else {
        return Err(failure("run_failed", "no run started"));
    };
    report.status = match run.status {
        RunStatus::Completed => "completed",
        RunStatus::CompletedWithWarnings => "completed_with_warnings",
        status => {
            let message = run
                .error
                .unwrap_or_else(|| format!("the run ended {status:?}"));
            return Err(failure("run_failed", message));
        }
    };
    Ok(())
}

/// The exit code for the next SIGINT or SIGTERM: 128 plus its number.
async fn signalled([interrupt, terminate]: &mut [Signal; 2]) -> i32 {
    tokio::select! {
        _ = interrupt.recv() => 130,
        _ = terminate.recv() => 143,
    }
}

/// Stops the workspace's tasks and runs, pass after pass, until it is quiet.
async fn stop_until_quiet(deps: &AssistantDeps) {
    loop {
        match quiet::stop_workspace(deps).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => tracing::warn!(error, "Failed to stop the workspace"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The instruction on stdin, unchanged.
fn instruction(stdin: std::io::Stdin) -> Result<String, Failure> {
    if stdin.is_terminal() {
        return Err(failure("usage", "pipe the instruction on stdin"));
    }
    let mut bytes = Vec::new();
    stdin
        .take(MAX_INSTRUCTION + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| failure("usage", format!("cannot read stdin: {error}")))?;
    checked_instruction(bytes)
}

fn checked_instruction(bytes: Vec<u8>) -> Result<String, Failure> {
    if bytes.len() as u64 > MAX_INSTRUCTION {
        return Err(failure("usage", "the instruction is longer than 1 MiB"));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| failure("usage", "the instruction is not valid UTF-8"))?;
    if text.trim().is_empty() {
        return Err(failure("usage", "the instruction is empty"));
    }
    Ok(text)
}

/// `CLAI_HOME`, resolved: set by the caller, an existing directory, and
/// neither the profile the user works in every day nor a folder holding it.
fn isolated_home() -> Result<PathBuf, Failure> {
    if std::env::var_os("CLAI_HOME").is_none_or(|home| home.is_empty()) {
        return Err(failure("clai_home_missing", "CLAI_HOME must be set"));
    }
    let home = paths::clai_home();
    let home = home.canonicalize().map_err(|error| {
        let message = format!("CLAI_HOME {}: {error}", home.display());
        failure("clai_home_missing", message)
    })?;
    let everyday = paths::real_home().map(|user| user.join(".clai"));
    let held = |everyday: PathBuf| {
        everyday
            .canonicalize()
            .is_ok_and(|path| path.starts_with(&home))
    };
    if everyday.is_some_and(held) {
        let message = "CLAI_HOME is or holds the everyday profile; use a disposable one";
        return Err(failure("everyday_profile", message));
    }
    Ok(home)
}

/// The workspace's enabled Main and the first connection saved on it, as
/// ids. The connection must exist and be enabled: unlike a desktop send or a
/// task, nothing falls back to another one. The profile may hold no
/// connection to a provider's CLI at all, so that no run can end up on one.
fn main_and_connection(state: &AppState, root: &Path) -> Result<(String, String), Failure> {
    let config = workspace_config::load(root)
        .map_err(|error| failure("profile_unusable", error.to_string()))?;
    let main = config
        .main_agent
        .filter(|main| main.enabled)
        .ok_or_else(|| {
            failure(
                "profile_unusable",
                "the workspace has no enabled Main agent",
            )
        })?;
    let connections = state
        .config_manager
        .lock()
        .map_err(|error| failure("profile_unusable", error.to_string()))?
        .get_provider_connections();
    let cli = connections
        .iter()
        .find(|any| providers::is_cli_provider(&any.protocol_id));
    if let Some(cli) = cli {
        let message = format!("{} is a CLI provider; remove it from the profile", cli.name);
        return Err(failure("cli_provider_unsupported", message));
    }
    let connection = main
        .provider_connection_ids
        .first()
        .and_then(|id| connections.iter().find(|connection| &connection.id == id))
        .ok_or_else(|| failure("no_connection", "Main has no saved provider connection"))?;
    if !connection.enabled {
        let message = format!("Main's connection {} is disabled", connection.name);
        return Err(failure("connection_disabled", message));
    }
    Ok((main.id, connection.id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instruction_must_be_text_of_a_bounded_size() {
        assert_eq!(
            checked_instruction(b" do it\n".to_vec()).unwrap(),
            " do it\n"
        );
        let refused = |bytes: Vec<u8>| checked_instruction(bytes).unwrap_err().message;
        assert_eq!(refused(b" \n\t".to_vec()), "the instruction is empty");
        assert_eq!(refused(vec![0xff]), "the instruction is not valid UTF-8");
        let limit = usize::try_from(MAX_INSTRUCTION).unwrap();
        assert!(checked_instruction(vec![b'a'; limit]).is_ok());
        assert_eq!(
            refused(vec![b'a'; limit + 1]),
            "the instruction is longer than 1 MiB"
        );
    }

    /// A message no run can take leaves the workspace unfinished: that is a
    /// failure, never a wait and never a success.
    #[tokio::test]
    async fn work_that_no_run_will_do_is_a_failure() {
        use crate::{ConfigManager, WorkspaceIndex};

        let (tmp, pool) = crate::db::test_support::workspace_pool().await;
        let config = ConfigManager::new_for_tests(Default::default(), tmp.path().join("app.json"));
        let deps = AssistantDeps {
            workspace_id: "ws-exec-left".to_string(),
            pool: pool.clone(),
            state: AppState::new(config, WorkspaceIndex::default()),
            host: Arc::new(NoUserHost),
        };
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        let mut report = Report::default();

        let go = "go".to_string();
        let run = run_instruction(&deps, &session, go, "gone", 0, &mut report);
        let error = tokio::time::timeout(std::time::Duration::from_secs(20), run)
            .await
            .expect("nothing is running, so there is nothing to wait for")
            .unwrap_err();

        assert_eq!(error.code, "not_quiet");
        assert!(error.message.contains(&session.id), "{error:?}");
        assert_eq!(report.run_id, None);
        assert_eq!(report.usage.unwrap().input, Some(0));
    }
}
