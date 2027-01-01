//! The core as a process of its own, with no window: the start-up of the
//! profile in `CLAI_HOME`, then clients over [`super::connection`].

use std::convert::Infallible;
use std::fs::{self, File};
use std::io;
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
    let run = home.join(RUN_DIR);
    let directory =
        open_directory(&home).map_err(|error| format!("Cannot open {}: {error}", run.display()))?;
    let _lock = lock(&home, &directory)?;
    tauri::async_runtime::block_on(async {
        // Before any work resumes: a core that cannot listen must not start it.
        let listener = connection::bind(&home)
            .map_err(|error| format!("Cannot listen for clients: {error}"))?;
        // Do not change an existing directory on a lock or bind failure.
        // No connection is accepted until after this, and accept checks the
        // peer's user even for clients already queued during startup.
        #[cfg(unix)]
        rustix::fs::fchmod(&directory, rustix::fs::Mode::RWXU)
            .map_err(|error| format!("Cannot secure {}: {error}", run.display()))?;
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

/// The profile itself may be a link. Its final `run` entry must be a
/// directory of its own before any lock or socket is created inside it.
fn open_directory(home: &Path) -> io::Result<File> {
    fs::create_dir_all(home)?;
    let run = home.join(RUN_DIR);
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&run)
    };
    #[cfg(windows)]
    let created = fs::create_dir(&run);
    match created {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let directory = options.open(run)?;
    #[cfg(windows)]
    if !directory.metadata()?.is_dir() {
        return Err(io::Error::other(
            "expected a directory, not a link or junction",
        ));
    }
    Ok(directory)
}

/// Makes this process the only core of the profile until it ends, however it
/// ends: the system releases the lock with the file.
fn lock(home: &Path, _directory: &File) -> Result<File, String> {
    const NAME: &str = "core.lock";
    let path = home.join(RUN_DIR).join(NAME);
    let open = || -> io::Result<File> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{openat, Mode, OFlags};
            // NONBLOCK also keeps a FIFO in the lock's place from hanging startup.
            let flags = OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::CLOEXEC
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK;
            File::from(openat(_directory, NAME, flags, Mode::RUSR | Mode::WUSR)?)
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            // The open directory handle denies deletion while we open this path.
            File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        Ok(file)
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
