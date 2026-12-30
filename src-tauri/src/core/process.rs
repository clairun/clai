//! The core as a process of its own, with no window: the start-up of the
//! profile in `CLAI_HOME`, then clients over [`super::connection`].

use std::convert::Infallible;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use super::connection::{self, Clients};
use super::methods::Core;
use crate::assistant::sandbox::filesystem::RUN_DIR;
use crate::{agents, commands, paths, startup};

/// Runs the core until the process is killed; returns only when it cannot
/// start or listen, and the caller then has to exit. What was running when it
/// died is closed by the next start, as after a crash of the desktop.
///
/// Until the desktop is a client of this process, `setup` in `lib.rs` runs the
/// same steps for its own core: a step added to one belongs in both.
pub fn run() -> Result<Infallible, String> {
    let home = paths::clai_home();
    // Before `load_state`, which can rewrite `config.json`.
    let _lock = lock(&home)?;
    tauri::async_runtime::block_on(async {
        // Before any work resumes: a core that cannot listen must not start it.
        let listener = connection::bind(&home)
            .map_err(|error| format!("Cannot listen for clients: {error}"))?;
        let clients = Arc::new(Clients::default());
        let core = Core {
            state: startup::load_state(None)?,
            host: clients.clone(),
        };
        startup::prepare_directories();
        match core.state.config_manager.lock() {
            Ok(config_manager) => startup::register_detected_providers(&config_manager),
            Err(error) => tracing::warn!("Skipping provider auto-detection: {error}"),
        }
        let state = core.state.clone();
        tokio::spawn(async move {
            if let Err(error) = commands::skills::sync_default_skill_source(&state).await {
                tracing::warn!("Failed to sync default skill source: {error}");
            }
        });
        startup::initialize_workspace_storage(&core.state).await?;
        startup::resume_open_workspaces(&core.state, core.host.clone());
        let scheduler = core.state.scheduler.clone();
        agents::init::populate_scheduler_from_workspace_agents(&scheduler, &core.state).await;
        agents::start_agent_runner(core.clone(), scheduler);
        match connection::accept(listener, core, clients).await {}
    })
}

/// Makes this process the only core of the profile until it ends, however it
/// ends: the system releases the lock with the file.
fn lock(home: &Path) -> Result<File, String> {
    let run = home.join(RUN_DIR);
    let path = run.join("core.lock");
    let open = || {
        std::fs::create_dir_all(&run)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700))?;
        }
        let mut options = File::options();
        options.write(true).create(true).truncate(false).open(&path)
    };
    let file = open().map_err(|error| format!("Cannot open {}: {error}", path.display()))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            format!("Another core runs on the profile {}", home.display())
        }
        std::fs::TryLockError::Error(error) => format!("Cannot lock {}: {error}", path.display()),
    })?;
    Ok(file)
}
