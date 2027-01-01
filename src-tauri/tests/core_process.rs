//! Runs the core as a process of its own, with no display, on a disposable
//! profile, and talks to it as a client does.
//!
//! No command starts the core yet, so a test starts its own test program
//! again, told by a variable of the child alone to be the core.

mod common;

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use clai_lib::core_process::{self, Client};
use common::{provider, says, Profile, WORKSPACE};
use serde_json::{json, Value};

/// What a child of this test program is: `core` or `client`.
const ROLE: &str = "CLAI_TEST_ROLE";
const DEADLINE: Duration = Duration::from_secs(60);

/// The profile a child was given. Without one it would use the user's own.
fn given_home() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("CLAI_HOME").unwrap_or_default());
    assert!(home.is_absolute(), "no profile given");
    home
}

/// Not a test: the core, in the child that has the role.
#[test]
fn core_child() {
    if std::env::var(ROLE).as_deref() != Ok("core") {
        return;
    }
    given_home();
    tracing_subscriber::fmt().with_env_filter("info").init();
    let Err(error) = core_process::run();
    panic!("{error}");
}

/// The child test `name` of this program, as `program`, in `role`.
fn child(program: &Path, name: &str, role: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--exact", name, "--nocapture"])
        .env(ROLE, role)
        .env("CLAI_HOME", home)
        .env("HOME", home.parent().unwrap())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        // Nothing here may leave this computer or reach the user's keyring,
        // not even when the core does what a test says it must not.
        .env("NO_PROXY", "127.0.0.1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
    command
}

/// A core, killed when dropped. A test that fails shows its log.
struct Core {
    child: Child,
    home: PathBuf,
    log: PathBuf,
}

impl Core {
    fn start(profile: &Profile) -> Self {
        Self::start_with(profile, |_| {})
    }

    fn start_with(profile: &Profile, edit: impl FnOnce(&mut Command)) -> Self {
        let program = std::env::current_exe().unwrap();
        let mut command = child(&program, "core_child", "core", &profile.home());
        edit(&mut command);
        Self::spawn(command, profile)
    }

    fn spawn(mut command: Command, profile: &Profile) -> Self {
        let log = profile
            .dir
            .path()
            .join(format!("{}.log", uuid::Uuid::new_v4()));
        let output = File::create(&log).unwrap();
        command.stdout(output.try_clone().unwrap()).stderr(output);
        Self {
            child: command.spawn().unwrap(),
            home: profile.home(),
            log,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap()
    }

    /// A client of this core, once it listens. The core may still be starting:
    /// it answers when it has.
    async fn client(&mut self) -> Client {
        let connected = tokio::time::timeout(DEADLINE, async {
            loop {
                match Client::connect(&self.home).await {
                    Ok(client) => return client,
                    Err(error) if self.child.try_wait().unwrap().is_some() => {
                        panic!("the core ended, {error}: {}", self.log());
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) =>
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("cannot connect, {error}: {}", self.log()),
                }
            }
        });
        let connected = connected.await;
        connected.unwrap_or_else(|_| panic!("the core does not listen: {}", self.log()))
    }

    /// Ends the core as `kill -9` does.
    fn kill(&mut self) {
        let _ = self.child.kill();
        self.child.wait().unwrap();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.kill();
        if std::thread::panicking() {
            println!("the core's log:\n{}", self.log());
        }
    }
}

/// A profile whose core reaches nothing but the provider at `url`: it has a
/// connection, so no provider program is looked for, the skills are not
/// synced, and the connection's key is in the profile, not in the keyring.
fn offline_profile(url: &str) -> Profile {
    let profile = Profile::new(url);
    make_offline(&profile);
    profile
}

fn make_offline(profile: &Profile) {
    profile.edit_config(|config| config["credentialStorage"] = json!("file"));
    disable_skills(profile);
    let credentials = profile.home().join("credentials");
    std::fs::create_dir(&credentials).unwrap();
    let keys = json!({ "run.clai.providers": { "provider-connection::conn": "unused" } });
    let file = json!({ "version": 1, "entries": keys });
    std::fs::write(credentials.join("credentials.json"), file.to_string()).unwrap();
}

fn disable_skills(profile: &Profile) {
    profile.edit_config(|config| {
        config["skillSources"] = json!([{
            "id": "skills",
            "name": "CLAI Skills",
            "enabled": false,
            "source": { "kind": "git", "uri": "https://github.com/clairun/clai-skills.git" },
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
        }]);
    });
}

async fn call(client: &mut Client, method: &str, params: Value) -> Value {
    let reply = tokio::time::timeout(DEADLINE, client.call(method, params))
        .await
        .unwrap_or_else(|_| panic!("no reply to {method}"));
    let result = reply.unwrap().unwrap();
    serde_json::from_str(&result).unwrap()
}

/// Sends `message` to the workspace's Main as the window does.
async fn send(client: &mut Client, workspace_id: &str, message: &str) -> Value {
    let params = json!({ "workspaceId": workspace_id });
    let binding = call(client, "workspace_get_or_create_session", params).await;
    let params = json!({
        "workspaceId": workspace_id,
        "sessionId": binding["session"]["id"],
        "message": message,
        "connectionId": "conn",
        "images": [],
    });
    call(client, "assistant_send_message", params).await
}

/// The conversation events up to and including the first of type `last`.
async fn events_until(client: &mut Client, last: &str) -> Vec<Value> {
    let mut events = Vec::new();
    let received = tokio::time::timeout(DEADLINE, async {
        loop {
            let event = client.event().await.unwrap();
            assert_eq!(event.name, "assistant://event");
            let envelope: Value = serde_json::from_str(&event.payload).unwrap();
            let is_last = envelope["event"]["type"] == last;
            events.push(envelope);
            if is_last {
                return;
            }
        }
    });
    let received = received.await;
    assert!(received.is_ok(), "no {last}: {events:?}");
    events
}

#[tokio::test]
async fn a_message_is_answered_and_its_events_reach_the_client() {
    let server = provider(|_| says("the answer"));
    let profile = offline_profile(&server.url);
    let config = std::fs::read(profile.config_path()).unwrap();
    let mut core = Core::start(&profile);
    let mut client = core.client().await;

    let sent = send(&mut client, WORKSPACE, "go").await;

    let run = &sent["run"]["id"];
    assert!(run.is_string(), "{sent}");
    let events = events_until(&mut client, "run_completed").await;
    let kinds: Vec<_> = events.iter().map(|event| &event["event"]["type"]).collect();
    for kind in [
        "message_created",
        "run_started",
        "assistant_message_completed",
    ] {
        assert!(kinds.contains(&&json!(kind)), "no {kind}: {kinds:?}");
    }
    let completed = events.last().unwrap();
    assert_eq!(completed["runId"], *run);
    assert_eq!(completed["workspaceId"], WORKSPACE);

    core.kill();
    let answers: Vec<String> = profile
        .rows("SELECT content_json FROM assistant_messages WHERE role = 'assistant'")
        .await;
    assert_eq!(answers.len(), 1);
    assert!(answers[0].contains("the answer"), "{answers:?}");
    // The start changed nothing but the skills' folder, which it fills in.
    let fields = |config: &[u8]| {
        let mut config: Value = serde_json::from_slice(config).unwrap();
        config.as_object_mut().unwrap().remove("skillSources");
        config
    };
    let config_after = std::fs::read(profile.config_path()).unwrap();
    assert_eq!(fields(&config_after), fields(&config));
}

async fn until(what: &str, mut probe: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !probe().await {
        assert!(started.elapsed() < DEADLINE, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The log of a core that refuses to start.
async fn refusal(core: &mut Core) -> String {
    until("the core ends", async || {
        core.child.try_wait().unwrap().is_some()
    })
    .await;
    assert!(!core.child.wait().unwrap().success());
    core.log()
}

#[test]
fn a_disposable_profile_has_no_grants_outside_it() {
    let profile = offline_profile("http://127.0.0.1:9");
    for id in [WORKSPACE, common::OTHER_WORKSPACE] {
        let config = clai_lib::workspace_config::load(&profile.root(id)).unwrap();
        let grants = config.main_agent.unwrap().execution.filesystem.extra_paths;
        assert!(grants
            .iter()
            .all(|grant| Path::new(&grant.path).starts_with(profile.dir.path())));
    }
}

#[cfg(unix)]
fn link_directory(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn link_directory(target: &Path, link: &Path) {
    let status = Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn a_link_to_the_profile_works_but_a_link_at_run_leaves_its_target_alone() {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let profile = offline_profile("http://127.0.0.1:9");
    let alias = profile.dir.path().join("a");
    link_directory(&profile.home(), &alias);
    let start = || {
        Core::start_with(&profile, |command| {
            command.env("CLAI_HOME", &alias);
        })
    };
    let mut core = start();
    call(&mut core.client().await, "workspace_list", json!({})).await;
    core.kill();

    let run = profile.home().join("run");
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&run).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::rename(&run, profile.home().join("previous")).unwrap();
    let project = profile.dir.path().join("project");
    fs::create_dir(&project).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();
    link_directory(&project, &run);
    fs::write(project.join("marker"), "original").unwrap();
    for count in [1, 2] {
        if count == 2 {
            fs::write(project.join("core.sock"), "occupied").unwrap();
        }
        let log = refusal(&mut start()).await;
        assert!(
            log.contains(&alias.join("run").display().to_string()),
            "{log}"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&project).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(&project).unwrap().count(), count);
        assert_eq!(fs::read(project.join("marker")).unwrap(), b"original");
        if count == 2 {
            assert_eq!(fs::read(project.join("core.sock")).unwrap(), b"occupied");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_lock_or_bind_leaves_the_directory_and_profile_unchanged() {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let profile = offline_profile("http://127.0.0.1:9");
    profile.edit_config(|config| config["skillSources"] = json!([]));
    let config = fs::read(profile.config_path()).unwrap();
    let run = profile.home().join("run");
    fs::create_dir(&run).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    let lock = run.join("core.lock");
    let socket = run.join("core.sock");
    let refused = async |reason: &str| {
        let log = refusal(&mut Core::start(&profile)).await;
        assert!(log.contains(reason), "{log}");
        assert_eq!(
            fs::metadata(&run).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read(profile.config_path()).unwrap(), config);
    };
    let target = profile.dir.path().join("target");
    symlink(&target, &lock).unwrap();
    refused("core.lock").await;
    assert!(!target.exists());
    assert_eq!(fs::read_link(&lock).unwrap(), target);
    fs::remove_file(&lock).unwrap();
    #[cfg(target_os = "linux")]
    {
        rustix::fs::mkfifoat(rustix::fs::CWD, &lock, rustix::fs::Mode::RWXU).unwrap();
        refused("core.lock").await;
        fs::remove_file(&lock).unwrap();
    }

    fs::write(&lock, "held").unwrap();
    let busy = File::options().write(true).open(&lock).unwrap();
    busy.try_lock().unwrap();
    refused("Another core runs").await;
    assert_eq!(fs::read(&lock).unwrap(), b"held");
    assert!(!socket.exists());
    drop(busy);
    fs::write(&socket, "occupied").unwrap();
    refused("core.sock").await;
    assert_eq!(fs::read(&lock).unwrap(), b"held");
    assert_eq!(fs::read(&socket).unwrap(), b"occupied");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use clai_lib::workspace_config::ScheduleKind;
    use common::{calls, Provider, OTHER_WORKSPACE};

    use super::*;

    const SCHEDULED: &str = "SELECT status FROM assistant_runs WHERE trigger = 'scheduled'";
    const ALL_RUNS: &str =
        "SELECT status || ':' || coalesce(error, '') FROM assistant_runs ORDER BY rowid";
    const INTERRUPTED: &str = "failed:App restarted while running";
    /// The schedule loop looks for due work 5 s after the start and at least
    /// every 5 s from then on.
    const PAST_A_CHECK: Duration = Duration::from_secs(8);

    /// A provider that answers nothing until the returned flag is set.
    fn held_provider(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> HeldProvider {
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let server = provider(move |body| {
            while !released.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            answer(body)
        });
        HeldProvider { server, release }
    }

    struct HeldProvider {
        server: Provider,
        release: Arc<AtomicBool>,
    }

    impl HeldProvider {
        fn release(&self) {
            self.release.store(true, Ordering::SeqCst);
        }
    }

    /// Makes the workspace's schedule due before the core starts.
    fn schedule_due(profile: &Profile) {
        profile.edit_workspace(|config| {
            config.schedule.enabled = true;
            config.schedule.kind = ScheduleKind::Interval {
                interval_minutes: 30,
            };
            config.schedule.next_run_at_unix_ms = Some(1);
        });
    }

    /// The other workspace is left with a run cut short and a message behind
    /// it. The next core closes the run, answers the message and runs the
    /// schedule that came due meanwhile, once.
    #[tokio::test]
    async fn a_start_recovers_resumes_and_fires_a_due_schedule_once() {
        let provider = held_provider(|_| says("done"));
        let profile = offline_profile(&provider.server.url);
        let mut killed = Core::start(&profile);
        let mut client = killed.client().await;
        send(&mut client, OTHER_WORKSPACE, "first").await;
        let second = send(&mut client, OTHER_WORKSPACE, "second").await;
        assert_eq!(second["queued"], true, "{second}");
        killed.kill();
        schedule_due(&profile);
        provider.release();

        let mut core = Core::start(&profile);
        core.client().await;

        let expected = [INTERRUPTED, "completed:"];
        until("the message left behind is answered", async || {
            let runs: Vec<String> = profile.rows_in(OTHER_WORKSPACE, ALL_RUNS).await;
            runs == expected
        })
        .await;
        until("the schedule fires", async || {
            profile.rows::<String>(SCHEDULED).await == ["completed"]
        })
        .await;
        tokio::time::sleep(PAST_A_CHECK).await;
        assert_eq!(profile.rows::<String>(ALL_RUNS).await, ["completed:"]);
        let runs: Vec<String> = profile.rows_in(OTHER_WORKSPACE, ALL_RUNS).await;
        assert_eq!(runs, expected);
    }

    #[tokio::test]
    async fn a_saved_pause_keeps_a_due_schedule_from_firing() {
        let server = provider(|_| says("done"));
        let profile = offline_profile(&server.url);
        profile.edit_config(|config| config["schedulerPaused"] = json!(true));
        schedule_due(&profile);
        let mut core = Core::start(&profile);
        let mut client = core.client().await;
        // A connection can queue before the scheduler starts. A reply cannot.
        call(&mut client, "workspace_list", json!({})).await;
        tokio::time::sleep(PAST_A_CHECK).await;
        call(&mut client, "workspace_list", json!({})).await;
        assert!(profile.rows::<String>(ALL_RUNS).await.is_empty());
    }

    /// While a core works, a second one on its profile ends and changes
    /// nothing. Once the first is killed, the next one takes over.
    #[tokio::test]
    async fn one_core_runs_on_a_profile() {
        let provider = held_provider(|_| says("done"));
        let profile = offline_profile(&provider.server.url);
        // The core narrows a directory it finds.
        let run_dir = profile.home().join("run");
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, PermissionsExt::from_mode(0o755)).unwrap();
        let mut first = Core::start(&profile);
        let mut client = first.client().await;
        send(&mut client, WORKSPACE, "go").await;
        let mode = std::fs::metadata(&run_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        until("the run is live", async || {
            profile.rows::<String>(ALL_RUNS).await == ["running:"]
        })
        .await;
        // A core that loads this config rewrites it: it adds the skills.
        profile.edit_config(|config| config["skillSources"] = json!([]));
        let config = std::fs::read(profile.config_path()).unwrap();

        let mut second = Core::start(&profile);
        let log = refusal(&mut second).await;

        assert!(log.contains("Another core runs on the profile"), "{log}");
        assert!(std::fs::read(profile.config_path()).unwrap() == config);
        assert_eq!(profile.rows::<String>(ALL_RUNS).await, ["running:"]);
        call(&mut client, "workspace_list", json!({})).await;

        first.kill();
        disable_skills(&profile);
        let mut next = Core::start(&profile);
        let mut client = next.client().await;
        call(&mut client, "workspace_list", json!({})).await;
        let runs: Vec<String> = profile.rows(ALL_RUNS).await;
        assert_eq!(runs[0], INTERRUPTED);
    }

    /// Its socket's path is longer than the system allows. It may have made
    /// `run` and the lock in it.
    #[tokio::test]
    async fn a_core_that_cannot_listen_leaves_the_profile_as_it_was() {
        let dir = tempfile::Builder::new()
            .prefix(&"long".repeat(30))
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let profile = Profile::new_in(dir, "http://127.0.0.1:9");
        make_offline(&profile);
        // A core that loads this config rewrites it: it adds the skills.
        profile.edit_config(|config| config["skillSources"] = json!([]));
        let config = std::fs::read(profile.config_path()).unwrap();

        let log = refusal(&mut Core::start(&profile)).await;

        assert!(log.contains("Cannot listen for clients"), "{log}");
        assert!(log.contains("/run/core.sock"), "{log}");
        assert!(std::fs::read(profile.config_path()).unwrap() == config);
        for workspace in [WORKSPACE, OTHER_WORKSPACE] {
            assert!(!profile.database(workspace).exists());
        }
    }

    /// A question asked with no client connected waits, and the next client
    /// finds and answers it.
    #[tokio::test]
    async fn a_question_waits_for_a_client() {
        let provider = held_provider(|body| {
            if body.contains("the-users-answer") {
                says("thanks")
            } else {
                calls("ask_user", &[json!({ "question": "Why?" })])
            }
        });
        let profile = offline_profile(&provider.server.url);
        let mut core = Core::start(&profile);
        let mut client = core.client().await;
        send(&mut client, WORKSPACE, "go").await;
        drop(client);
        provider.release();
        until("the question is asked", async || {
            let calls = "SELECT tool_name FROM assistant_tool_calls";
            profile.rows::<String>(calls).await == ["ask_user"]
        })
        .await;

        let mut client = core.client().await;
        let mut asks = Value::Null;
        until("the question is listed", async || {
            let params = json!({ "workspaceId": WORKSPACE });
            asks = call(&mut client, "assistant_list_pending_asks", params).await;
            asks != json!([])
        })
        .await;
        assert_eq!(asks[0]["question"], "Why?", "{asks}");
        let answer = json!({ "pendingId": asks[0]["pendingId"], "answer": "the-users-answer" });
        let params = json!({ "request": answer });
        call(&mut client, "assistant_submit_user_input", params).await;

        events_until(&mut client, "run_completed").await;
    }

    /// As on the desktop's first start: the provider programs found become
    /// connections, a workspace is made and the default skills are fetched,
    /// here with a `git` that only notes how it was called.
    #[tokio::test]
    async fn a_new_profile_starts_as_on_the_desktop() {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let programs = dir.path().join("programs");
        let git_calls = dir.path().join("git-calls");
        std::fs::create_dir(&programs).unwrap();
        symlink("/usr/bin/which", programs.join("which")).unwrap();
        let git = format!("echo \"$@\" >> '{}'; exit 1", git_calls.display());
        for (name, script) in [("claude", "exit 1"), ("git", git.as_str())] {
            let program = programs.join(name);
            std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        }
        let profile = Profile { dir };
        let mut core = Core::start_with(&profile, |command| {
            command.env("PATH", &programs);
        });
        let mut client = core.client().await;

        let connections = call(&mut client, "provider_connection_list", json!({})).await;
        let connections = connections.as_array().unwrap();
        assert_eq!(connections.len(), 1, "{connections:?}");
        assert_eq!(connections[0]["providerId"], "claude-code");
        let workspaces = call(&mut client, "workspace_list", json!({})).await;
        assert_eq!(workspaces.as_array().unwrap().len(), 1, "{workspaces}");
        until("the skills are fetched", async || {
            let called = std::fs::read_to_string(&git_calls).unwrap_or_default();
            called.starts_with("clone https://github.com/clairun/clai-skills.git ")
        })
        .await;
    }

    /// Not a test: a client, in the child that has the role.
    #[tokio::test]
    async fn client_child() {
        if std::env::var(ROLE).as_deref() != Ok("client") {
            return;
        }
        let mut client = match Client::connect(&given_home()).await {
            Ok(client) => client,
            Err(error) => return println!("client: not connected: {:?}", error.kind()),
        };
        match client.call("workspace_list", json!({})).await {
            Ok(reply) => println!("client: answered: {}", reply.is_ok()),
            Err(_) => println!("client: disconnected"),
        }
    }

    /// Needs root, to run children as two other users; they need no account.
    /// CI runs it on its throwaway Linux machine, and nothing else should.
    #[tokio::test]
    #[ignore = "needs root: run by its own step in CI"]
    async fn only_the_cores_user_reaches_it() {
        use std::os::unix::process::CommandExt;

        const OWNER: u32 = 54_321;
        const OTHER: u32 = 54_322;

        // Where every user can read the program and pass through to `run`.
        let dir = tempfile::tempdir().unwrap();
        let open = |path: &Path, mode| {
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        };
        open(dir.path(), 0o755);
        let program = dir.path().join("program");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        open(&program, 0o755);
        let profile = Profile::new_in(dir, "http://127.0.0.1:9");
        make_offline(&profile);
        let home = profile.home();
        open(&home, 0o755);
        let owner = format!("{OWNER}:{OWNER}");
        let owned = Command::new("chown")
            .arg("-R")
            .arg(owner)
            .arg(&home)
            .status();
        assert!(owned.unwrap().success(), "run this as root");
        let as_user = |id: u32, name: &str, role: &str| {
            let mut command = child(&program, name, role, &home);
            command.uid(id).gid(id).current_dir("/").env("HOME", &home);
            command
        };
        let client = async |id| {
            let command = as_user(id, "linux::client_child", "client");
            let mut command = tokio::process::Command::from(command);
            let output = command.kill_on_drop(true).output();
            let output = tokio::time::timeout(DEADLINE, output).await;
            String::from_utf8(output.expect("in time").unwrap().stdout).unwrap()
        };
        let core = Core::spawn(as_user(OWNER, "core_child", "core"), &profile);

        until("the core answers its own user", async || {
            client(OWNER).await.contains("client: answered: true")
        })
        .await;
        let refused = client(OTHER).await;
        assert!(
            refused.contains("client: not connected: PermissionDenied"),
            "{refused}"
        );

        // The check on each connection holds without the directory's.
        open(&home.join("run"), 0o755);
        open(&home.join("run/core.sock"), 0o777);
        let refused = client(OTHER).await;
        assert!(
            refused.contains("client: disconnected"),
            "{refused}{}",
            core.log()
        );
        assert!(client(OWNER).await.contains("client: answered: true"));
    }
}
