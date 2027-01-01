//! Runs the built `clai exec` the way a test or a script does: a disposable
//! profile, a provider on this computer, the instruction on stdin, and
//! nothing but its one line, its exit code and the profile to judge it by.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clai_lib::{workspace_config, AppConfig, WorkspaceConfig};
use serde_json::{json, Value};
use tempfile::TempDir;

const CLAI: &str = env!("CARGO_BIN_EXE_clai");
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_WORKSPACE: &str = "33333333-3333-4333-8333-333333333333";
const TEAMMATE: &str = "44444444-4444-4444-8444-444444444444";
const NO_WORKSPACE: &str = "55555555-5555-4555-8555-555555555555";
const ASKS_FIRST: &str = "git push origin main";
const REFUSAL: &str =
    "No user is present in this run, so this request was refused without asking. \
    The command was not run. Continue without it, or end your turn and say what is blocked.";
/// What the provider reports for each request.
const INPUT_TOKENS: i64 = 7;
const OUTPUT_TOKENS: i64 = 3;

/// An OpenAI-compatible server on this computer.
struct Provider {
    url: String,
    requests: Arc<AtomicUsize>,
}

/// A provider that answers each request, given its body, with what `answer`
/// returns.
fn provider(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> Provider {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let (answer, count) = (Arc::new(answer), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, answer, count) = (stream.unwrap(), answer.clone(), count.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let reply = answer(std::str::from_utf8(&body).unwrap());
                // Anything but a stream is the provider refusing the request.
                let status = if reply.starts_with("data:") {
                    "200 OK"
                } else {
                    "400 Bad Request"
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                stream.write_all((head + &reply).as_bytes()).unwrap();
            });
        }
    });
    Provider { url, requests }
}

/// One reply: a stream of one chunk, with its token counts.
fn reply(delta: Value, finish: &str) -> String {
    let chunk = json!({
        "id": "reply",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        "usage": {
            "prompt_tokens": INPUT_TOKENS,
            "completion_tokens": OUTPUT_TOKENS,
            "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS,
        },
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// A reply that ends the turn with `text`.
fn says(text: &str) -> String {
    reply(json!({ "role": "assistant", "content": text }), "stop")
}

/// A reply that calls `tool` once per element of `arguments`.
fn calls(tool: &str, arguments: &[Value]) -> String {
    let calls: Vec<_> = arguments
        .iter()
        .enumerate()
        .map(|(index, arguments)| {
            json!({
                "index": index,
                "id": format!("call-{index}"),
                "type": "function",
                "function": { "name": tool, "arguments": arguments.to_string() },
            })
        })
        .collect();
    reply(
        json!({ "role": "assistant", "tool_calls": calls }),
        "tool_calls",
    )
}

/// Whether the request already carries a tool result.
fn has_tool_result(body: &str) -> bool {
    let body: Value = serde_json::from_str(body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    messages.iter().any(|message| message["role"] == "tool")
}

/// A disposable profile: `CLAI_HOME` with one workspace whose Main uses the
/// connection `conn`, and a second workspace `exec` has no business in. It
/// lies inside the home directory `exec` is given and outside `/tmp`: with
/// its default network mode the sandbox runs no command for a workspace
/// elsewhere. Its folders have short names: the sandbox's proxy listens on a
/// socket beside the workspaces, and a socket's path holds 107 bytes.
struct Profile {
    dir: TempDir,
}

impl Profile {
    fn new(url: &str) -> Self {
        let profile = Self {
            dir: tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
        };
        std::fs::create_dir_all(profile.home()).unwrap();
        profile.edit_config(|config| {
            config["providerConnections"] = json!([{
                "id": "conn",
                "name": "local",
                "protocolId": "openai",
                "providerId": "ollama",
                "authMode": "developer_api_key",
                "baseUrl": url,
                "secretRef": "provider-connection::conn",
                "modelId": "model",
                "enabled": true,
                "createdAt": 1,
                "updatedAt": 1,
            }]);
        });
        for id in [WORKSPACE, OTHER_WORKSPACE] {
            let mut config = WorkspaceConfig::new(id.into(), id.into(), 1, "main".into());
            config.main_agent.as_mut().unwrap().provider_connection_ids = vec!["conn".into()];
            workspace_config::save(&profile.root(id), &config).unwrap();
        }
        profile
    }

    /// `CLAI_HOME`.
    fn home(&self) -> PathBuf {
        self.dir.path().join("p")
    }

    fn root(&self, workspace_id: &str) -> PathBuf {
        self.home().join("w").join(workspace_id)
    }

    fn config_path(&self) -> PathBuf {
        self.home().join("config.json")
    }

    /// Rewrites the profile's `config.json`, in the form the app saves.
    fn edit_config(&self, edit: impl FnOnce(&mut Value)) {
        let mut config = match std::fs::read(self.config_path()) {
            Ok(saved) => serde_json::from_slice(&saved).unwrap(),
            Err(_) => serde_json::to_value(AppConfig {
                workspace_dirs: vec![self.home().join("w")],
                ..AppConfig::default()
            })
            .unwrap(),
        };
        edit(&mut config);
        let config: AppConfig = serde_json::from_value(config).unwrap();
        let saved = serde_json::to_string_pretty(&config).unwrap();
        std::fs::write(self.config_path(), saved).unwrap();
    }

    fn edit_workspace(&self, edit: impl FnOnce(&mut WorkspaceConfig)) {
        let root = self.root(WORKSPACE);
        let mut config = workspace_config::load(&root).unwrap();
        edit(&mut config);
        workspace_config::save(&root, &config).unwrap();
    }

    fn database(&self, workspace_id: &str) -> PathBuf {
        workspace_config::data_path(&self.root(workspace_id))
    }

    /// `clai exec` for the profile's workspace, with no display.
    fn exec(&self) -> Command {
        self.exec_in(WORKSPACE)
    }

    fn exec_in(&self, workspace_id: &str) -> Command {
        let mut command = Command::new(CLAI);
        command
            .args(["exec", "--workspace-id", workspace_id])
            .env("HOME", self.dir.path())
            .env("CLAI_HOME", self.home())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        command
    }

    /// One value per row of `sql` in the workspace's database.
    async fn rows<T>(&self, sql: &str) -> Vec<T>
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
    {
        let url = format!("sqlite://{}", self.database(WORKSPACE).display());
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let rows = sqlx::query_scalar(sql).fetch_all(&pool).await.unwrap();
        pool.close().await;
        rows
    }
}

/// How one `exec` ended.
struct Ended {
    code: i32,
    /// The one line, parsed.
    line: Value,
    took: Duration,
}

/// Runs `command` with `instruction` on stdin, within the test's own
/// deadline, and checks that stdout is exactly one line of JSON.
fn run(command: Command, instruction: &str) -> Ended {
    run_and(command, instruction, |_| {})
}

/// [`run`], calling `during` with the process id once it has its input.
fn run_and(mut command: Command, instruction: &str, during: impl FnOnce(u32)) -> Ended {
    const DEADLINE: Duration = Duration::from_secs(120);

    let started = Instant::now();
    // The pipes are read once it has ended: a verbose log would fill them.
    command
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A start refused for its arguments ends without reading it.
    let _ = stdin.write_all(instruction.as_bytes());
    drop(stdin);
    during(child.id());
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > DEADLINE {
            child.kill().unwrap();
            panic!("clai exec was still running after {DEADLINE:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout.strip_suffix('\n').unwrap_or_else(|| {
        panic!("stdout does not end in a newline: {stdout:?}\nstderr: {stderr}");
    });
    assert!(!line.contains('\n'), "more than one line: {stdout:?}");
    let line = serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("{error}: {stdout:?}\nstderr: {stderr}"));
    Ended {
        code: output.status.code().expect("clai exec was killed"),
        line,
        took,
    }
}

/// The acceptance check: a permitted command really runs, one that needs a
/// person is refused without a wait, and the line reports what the database
/// holds.
#[tokio::test]
async fn one_instruction_runs_to_its_end_with_nobody_present() {
    let value = uuid::Uuid::new_v4().to_string();
    let writes = format!("echo {value} > proof.txt");
    let commands = [
        json!({ "command": writes }),
        json!({ "command": ASKS_FIRST }),
    ];
    let server = provider(move |body| {
        if has_tool_result(body) {
            says("done")
        } else {
            calls("bash_exec", &commands)
        }
    });
    let profile = Profile::new(&server.url);
    // The app's first load of a profile it never saved adds the bundled
    // skill source to `config.json`. Nothing else may change it.
    refused(profile.exec_in(NO_WORKSPACE), "go", "workspace_not_found");
    let config_before = std::fs::read(profile.config_path()).unwrap();

    let ended = run(profile.exec(), "go");

    let line = &ended.line;
    assert_eq!(ended.code, 0, "{line}");
    assert_eq!(line["status"], "completed_with_warnings", "{line}");
    assert_eq!(line["error"], Value::Null);
    assert_eq!(line["workspace_id"], WORKSPACE);
    assert_eq!(line["final_text"], "done");
    assert_eq!(line["clai_version"], env!("CARGO_PKG_VERSION"));
    let database = profile.database(WORKSPACE);
    assert_eq!(line["database"], database.to_str().unwrap());
    assert_eq!(
        line["usage"],
        json!({
            "input": 2 * INPUT_TOKENS,
            "output": 2 * OUTPUT_TOKENS,
            "cache_read": null,
            "cache_write": null,
            "reasoning": null,
            "complete": true,
        })
    );
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    assert!(ended.took < Duration::from_secs(60), "{:?}", ended.took);

    // First what the database says of each command: it names a failure.
    let tool_calls: Vec<String> = profile
        .rows(
            "SELECT status || ':' || coalesce(error, '') FROM assistant_tool_calls \
             ORDER BY json_extract(params_json, '$.command') LIKE 'git%'",
        )
        .await;
    assert_eq!(
        tool_calls,
        ["completed:".into(), format!("failed:{REFUSAL}")]
    );
    let proof = std::fs::read_to_string(profile.root(WORKSPACE).join("proof.txt"));
    assert_eq!(proof.unwrap().trim(), value, "the command did not run");
    let runs: Vec<String> = profile
        .rows("SELECT id || ':' || session_id || ':' || status FROM assistant_runs")
        .await;
    let (run, session) = (&line["run_id"], &line["session_id"]);
    let expected = format!(
        "{}:{}:completed_with_warnings",
        run.as_str().unwrap(),
        session.as_str().unwrap()
    );
    assert_eq!(runs, [expected]);

    let config_after = std::fs::read(profile.config_path()).unwrap();
    assert!(config_before == config_after, "exec rewrote config.json");
    assert!(
        !profile.database(OTHER_WORKSPACE).exists(),
        "exec opened a workspace it was not asked for"
    );
}

/// Adds a teammate, whose connection is `connection`, to the profile's
/// workspace.
fn add_teammate(profile: &Profile, connection: &str) {
    let main = workspace_config::load(&profile.root(WORKSPACE)).unwrap();
    let mut behavior = serde_json::to_value(main.main_agent.unwrap()).unwrap();
    behavior["id"] = json!("definition");
    behavior["name"] = json!("Teammate");
    behavior["providerConnectionIds"] = json!([connection]);
    profile.edit_config(|config| {
        config["agentDefinitions"] =
            json!([{ "id": "definition", "revision": 1, "behavior": behavior }]);
    });
    profile.edit_workspace(|config| {
        let assignment = json!({
            "id": TEAMMATE,
            "agentDefinitionId": "definition",
            "enabled": true,
            "createdAt": 1,
            "updatedAt": 1,
        });
        config.assignments = vec![serde_json::from_value(assignment).unwrap()];
    });
}

const MAIN_INSTRUCTION: &str = "main-instruction";
const TEAMMATE_REPORT: &str = "teammate-report";

/// A provider for a Main that assigns one task to the teammate and answers
/// `all done` once it reads the teammate's report, and for a teammate that
/// runs `command` and then reports.
fn team_provider(command: String) -> Provider {
    provider(move |body| {
        let again = has_tool_result(body);
        if !body.contains(MAIN_INSTRUCTION) {
            return if again {
                says(TEAMMATE_REPORT)
            } else {
                calls("bash_exec", &[json!({ "command": command })])
            };
        }
        if body.contains(TEAMMATE_REPORT) {
            says("all done")
        } else if again {
            says("assigned")
        } else {
            let task = json!({
                "workspaceAgentId": TEAMMATE,
                "title": "task",
                "instructions": "teammate-instruction",
            });
            calls("workspace_assignTask", &[task])
        }
    })
}

/// With a team, the workspace is quiet only once the teammate has finished
/// and Main has read its result: `exec` ends then, not after Main's turn.
#[tokio::test]
async fn a_task_given_to_a_teammate_is_waited_for() {
    let value = uuid::Uuid::new_v4().to_string();
    // Slow enough for Main's own turn to end first, as a rule.
    let server = team_provider(format!("sleep 1; echo {value} > proof.txt"));
    let profile = Profile::new(&server.url);
    add_teammate(&profile, "conn");

    let ended = run(profile.exec(), MAIN_INSTRUCTION);

    let line = &ended.line;
    assert_eq!(ended.code, 0, "{line}");
    assert_eq!(line["status"], "completed", "{line}");
    assert_eq!(line["final_text"], "all done");
    let proof = std::fs::read_to_string(profile.root(WORKSPACE).join("proof.txt"));
    assert_eq!(proof.unwrap().trim(), value, "the teammate did not run");
    let tasks: Vec<String> = profile.rows("SELECT status FROM workspace_tasks").await;
    assert_eq!(tasks, ["completed"]);
    let unfinished: Vec<String> = profile
        .rows("SELECT id FROM assistant_runs WHERE status NOT LIKE 'completed%'")
        .await;
    assert!(unfinished.is_empty());
    let session = line["session_id"].as_str().unwrap();
    let last_run: Vec<String> = profile
        .rows(&format!(
            "SELECT id FROM assistant_runs WHERE session_id = '{session}' \
             ORDER BY started_at DESC, id DESC LIMIT 1"
        ))
        .await;
    assert_eq!(line["run_id"], last_run[0], "not Main's last run");

    // Every run of the workspace is counted: Main's and the teammate's.
    let requests = i64::try_from(server.requests.load(Ordering::SeqCst)).unwrap();
    assert!(requests >= 4, "{requests}");
    assert_eq!(line["usage"]["input"], requests * INPUT_TOKENS);
    assert_eq!(line["usage"]["output"], requests * OUTPUT_TOKENS);
    assert_eq!(line["usage"]["complete"], true);
}

/// A run that fails is a failure of `exec`, with the provider's reason.
#[tokio::test]
async fn a_run_that_fails_is_reported_as_failed() {
    let server = provider(|_| json!({ "error": { "message": "no such model" } }).to_string());
    let profile = Profile::new(&server.url);
    // The connection's key is not in the profile. The user's keyring would
    // be asked for it over this bus, which hangs up on whoever calls.
    let socket = tempfile::tempdir().unwrap();
    let bus = UnixListener::bind(socket.path().join("bus")).unwrap();
    let asked = std::thread::spawn(move || bus.accept().is_ok());
    let mut exec = profile.exec();
    let address = format!("unix:path={}", socket.path().join("bus").display());
    exec.env("DBUS_SESSION_BUS_ADDRESS", address);

    let ended = run(exec, "go");
    assert!(!asked.is_finished(), "exec asked the keyring");

    let line = &ended.line;
    assert_eq!(ended.code, 1, "{line}");
    assert_eq!(line["status"], "failed", "{line}");
    assert_eq!(line["error"]["code"], "run_failed", "{line}");
    let reason = line["error"]["message"].as_str().unwrap();
    assert!(reason.contains("no such model"), "{line}");
    assert!(line.get("final_text").is_none(), "{line}");
    let runs: Vec<String> = profile
        .rows("SELECT id || ':' || status FROM assistant_runs")
        .await;
    let run = line["run_id"].as_str().unwrap();
    assert_eq!(runs, [format!("{run}:failed")]);
}

/// A teammate nobody can reach is no reason to wait: its task fails when
/// it is assigned, Main is told, and `exec` ends with Main's turn.
#[tokio::test]
async fn a_teammate_without_a_connection_is_not_waited_for() {
    let server = team_provider("true".to_string());
    let profile = Profile::new(&server.url);
    add_teammate(&profile, "deleted");

    let ended = run(profile.exec(), MAIN_INSTRUCTION);

    let line = &ended.line;
    assert_eq!(ended.code, 0, "{line}");
    assert_eq!(line["status"], "completed", "{line}");
    assert_eq!(line["final_text"], "assigned");
    assert!(ended.took < Duration::from_secs(60), "{:?}", ended.took);
    let tasks: Vec<String> = profile
        .rows("SELECT status || ': ' || error FROM workspace_tasks")
        .await;
    assert_eq!(
        tasks,
        ["failed: Agent 'Teammate' has no active provider connection."]
    );
}

#[test]
fn a_turn_is_sent_with_the_connections_thinking_level() {
    let (sent, bodies) = std::sync::mpsc::channel();
    let server = provider(move |body| {
        sent.send(body.to_string()).unwrap();
        says("done")
    });
    let profile = Profile::new(&server.url);
    profile.edit_config(|config| {
        config["providerConnections"][0]["thinkingLevel"] = json!("medium");
    });

    let ended = run(profile.exec(), "go");

    assert_eq!(ended.code, 0, "{}", ended.line);
    let body: Value = serde_json::from_str(&bodies.try_recv().unwrap()).unwrap();
    assert_eq!(body["reasoning_effort"], "medium");
}

/// Checks that `command` ends before anything starts: exit 2, the line says
/// why, and no provider is asked.
fn refused(command: Command, instruction: &str, code: &str) {
    let ended = run(command, instruction);
    let line = &ended.line;
    assert_eq!(ended.code, 2, "{code}: {line}");
    assert_eq!(line["status"], "not_started", "{code}: {line}");
    assert_eq!(line["error"]["code"], code, "{line}");
    assert_eq!(line["usage"], Value::Null, "{code}: {line}");
    for absent in ["session_id", "run_id", "final_text"] {
        assert!(line.get(absent).is_none(), "{code}: {line}");
    }
}

#[test]
fn a_start_that_cannot_work_ends_before_anything_runs() {
    let server = provider(|_| says("done"));
    let profile = Profile::new(&server.url);
    let with_args = |args: &[&str]| {
        let mut command = Command::new(CLAI);
        command.args(args).env("CLAI_HOME", profile.home());
        command
    };

    refused(with_args(&["exec"]), "go", "usage");
    refused(
        with_args(&["exec", "--workspace", WORKSPACE]),
        "go",
        "usage",
    );
    let extra = ["exec", "--workspace-id", WORKSPACE, "--timeout", "5"];
    refused(with_args(&extra), "go", "usage");
    let not_text = std::ffi::OsStr::from_bytes(b"\xff");
    let mut unreadable = with_args(&["exec", "--workspace-id"]);
    unreadable.arg(not_text);
    refused(unreadable, "go", "usage");
    refused(profile.exec(), " \n", "usage");
    refused(profile.exec(), "", "usage");

    let mut unset = profile.exec();
    unset.env_remove("CLAI_HOME");
    refused(unset, "go", "clai_home_missing");
    let mut missing = profile.exec();
    missing.env("CLAI_HOME", profile.dir.path().join("absent"));
    refused(missing, "go", "clai_home_missing");
    assert!(!profile.dir.path().join("absent").exists());

    // The profile a user of this home works in every day.
    let user = tempfile::tempdir().unwrap();
    std::fs::create_dir(user.path().join(".clai")).unwrap();
    let mut everyday = profile.exec();
    everyday
        .env("HOME", user.path())
        .env("CLAI_HOME", user.path().join(".clai"));
    refused(everyday, "go", "everyday_profile");
    let mut holds_it = profile.exec();
    holds_it
        .env("HOME", user.path())
        .env("CLAI_HOME", user.path());
    refused(holds_it, "go", "everyday_profile");
    assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_dir(user.path().join(".clai"))
            .unwrap()
            .count(),
        0
    );

    refused(profile.exec_in(NO_WORKSPACE), "go", "workspace_not_found");

    let main = |edit: fn(&mut workspace_config::WorkspaceAgent)| {
        profile.edit_workspace(|config| edit(config.main_agent.as_mut().unwrap()));
    };
    main(|main| main.enabled = false);
    refused(profile.exec(), "go", "profile_unusable");
    main(|main| main.enabled = true);
    main(|main| main.provider_connection_ids.clear());
    refused(profile.exec(), "go", "no_connection");
    main(|main| main.provider_connection_ids = vec!["deleted".into(), "conn".into()]);
    refused(profile.exec(), "go", "no_connection");
    main(|main| main.provider_connection_ids = vec!["conn".into()]);
    let connection = |field: &str, value: Value| {
        profile.edit_config(|config| config["providerConnections"][0][field] = value);
    };
    connection("enabled", json!(false));
    refused(profile.exec(), "go", "connection_disabled");
    // A connection to a provider's CLI is named first, even switched off,
    connection("protocolId", json!("claude-code"));
    refused(profile.exec(), "go", "cli_provider_unsupported");
    connection("enabled", json!(true));
    connection("protocolId", json!("openai"));
    // and even when no agent uses it.
    profile.edit_config(|config| {
        let mut cli = config["providerConnections"][0].clone();
        cli["id"] = json!("cli");
        cli["protocolId"] = json!("codex");
        let connections = config["providerConnections"].as_array_mut().unwrap();
        connections.push(cli);
    });
    refused(profile.exec(), "go", "cli_provider_unsupported");

    assert!(
        !profile.database(WORKSPACE).exists(),
        "a refused start opened the database"
    );
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

#[test]
fn a_workspace_outside_the_profile_is_refused_unopened() {
    let server = provider(|_| says("done"));
    let profile = Profile::new(&server.url);
    let elsewhere = profile.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let root = elsewhere.join(WORKSPACE);
    std::fs::rename(profile.root(WORKSPACE), &root).unwrap();
    profile.edit_config(|config| config["workspaceDirs"] = json!([elsewhere]));

    refused(profile.exec(), "go", "workspace_outside_home");

    assert!(!workspace_config::data_path(&root).exists());
}

/// The command is one that asks first, so [`REFUSAL`] would show that the
/// approval came before the check.
#[test]
fn a_workspaces_folder_too_long_for_the_proxy_socket_is_refused_before_approval() {
    let server = provider(|body| {
        let body: Value = serde_json::from_str(body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        match messages.iter().find(|message| message["role"] == "tool") {
            Some(result) => says(&result["content"].to_string()),
            None => calls("bash_exec", &[json!({ "command": ASKS_FIRST })]),
        }
    });
    let profile = Profile::new(&server.url);
    let folder = profile.home().join("w".repeat(80));
    std::fs::rename(profile.home().join("w"), &folder).unwrap();
    profile.edit_config(|config| config["workspaceDirs"] = json!([folder]));

    let ended = run(profile.exec(), "go");

    assert_eq!(ended.line["status"], "completed_with_warnings");
    let result = ended.line["final_text"].as_str().unwrap();
    let refusal = format!(
        "Sandboxed shell is unavailable: Allowlist mode needs a shorter path to the folder \
         containing your workspaces. This path is {} bytes. The limit is 79 bytes.",
        folder.as_os_str().len()
    );
    assert!(result.contains(&refusal), "{result}");
}

/// The profile was never saved by the app, so a load that accepted it would
/// rewrite `config.json`.
#[test]
fn a_profile_without_exactly_one_workspace_directory_is_refused_untouched() {
    let server = provider(|_| says("done"));
    let profile = Profile::new(&server.url);
    let files = || {
        let mut find = Command::new("find");
        find.arg(profile.dir.path()).args(["-printf", "%p %T@\n"]);
        String::from_utf8(find.output().unwrap().stdout).unwrap()
    };
    let (used, absent) = (profile.home().join("w"), profile.home().join("absent"));
    for dirs in [json!([]), json!([used, absent])] {
        profile.edit_config(|config| config["workspaceDirs"] = dirs);
        let config_before = std::fs::read(profile.config_path()).unwrap();
        let files_before = files();

        refused(profile.exec(), "go", "profile_unusable");

        assert_eq!(std::fs::read(profile.config_path()).unwrap(), config_before);
        assert_eq!(files(), files_before);
    }
}

/// Each `exec` on a profile counts its own tokens. Work an earlier process
/// left behind is not this instruction's: `exec` starts nothing on top of it.
#[tokio::test]
async fn a_workspace_with_work_left_behind_is_refused() {
    let server = provider(|_| says("done"));
    let profile = Profile::new(&server.url);
    let first = run(profile.exec(), "go");
    assert_eq!(first.code, 0, "{}", first.line);
    assert_eq!(first.line["status"], "completed");
    // A second one counts its own tokens only.
    let second = run(profile.exec(), "go");
    assert_eq!(second.code, 0, "{}", second.line);
    assert_eq!(
        second.line["usage"]["input"], INPUT_TOKENS,
        "{}",
        second.line
    );
    let session = second.line["session_id"].as_str().unwrap();
    let _: Vec<i64> = profile
        .rows(&format!(
            "INSERT INTO session_signals (id, target_session_id, kind, status, created_at) \
             VALUES ('left', '{session}', 'user_message', 'pending', 1) RETURNING 1"
        ))
        .await;

    refused(profile.exec(), "go", "workspace_not_quiet");

    let sessions: Vec<String> = profile.rows("SELECT id FROM assistant_sessions").await;
    assert_eq!(sessions.len(), 2);
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

/// A command that runs until it is killed, and the text that finds it among
/// this computer's processes.
fn endless_command() -> (String, String) {
    let marker = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000 + 1_000_000_000).to_string();
    (format!("sleep {marker}"), marker)
}

/// Whether a process with `marker` on its command line exists.
fn is_running(marker: &str) -> bool {
    let processes = std::fs::read_dir("/proc").unwrap().flatten();
    let mut command_lines =
        processes.filter_map(|process| std::fs::read(process.path().join("cmdline")).ok());
    command_lines.any(|line| String::from_utf8_lossy(&line).contains(marker))
}

/// Sends `signal` to `exec` twice, as `timeout` does, once the command with
/// `marker` runs.
fn interrupt(signal: &str, pid: u32, marker: &str) {
    let started = Instant::now();
    while !is_running(marker) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the command never ran"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..2 {
        let sent = Command::new("kill")
            .args([signal, &pid.to_string()])
            .status();
        assert!(sent.unwrap().success());
    }
}

/// What every interrupted `exec` leaves: its line and exit code, no run
/// that has not ended, and no command still running.
async fn assert_stopped(profile: &Profile, ended: &Ended, code: i32, marker: &str) {
    let line = &ended.line;
    assert_eq!(ended.code, code, "{line}");
    assert_eq!(line["status"], "cancelled", "{line}");
    assert_eq!(line["error"]["code"], "interrupted", "{line}");
    let unfinished: Vec<String> = profile
        .rows("SELECT status FROM assistant_runs WHERE status NOT IN ('completed', 'cancelled')")
        .await;
    assert!(unfinished.is_empty(), "{unfinished:?}");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!is_running(marker), "the command outlived exec");
}

/// SIGTERM while a command runs: the run is cancelled, the command is gone
/// and the workspace takes the next instruction.
#[tokio::test]
async fn a_signal_stops_the_run_and_its_command() {
    let (command, marker) = endless_command();
    let server = provider(move |body| {
        if body.contains("next-instruction") {
            says("done")
        } else {
            calls("bash_exec", &[json!({ "command": command })])
        }
    });
    let profile = Profile::new(&server.url);

    let ended = run_and(profile.exec(), "first-instruction", |pid| {
        interrupt("-TERM", pid, &marker);
    });

    assert_stopped(&profile, &ended, 143, &marker).await;
    let runs: Vec<String> = profile.rows("SELECT status FROM assistant_runs").await;
    assert_eq!(runs, ["cancelled"]);
    let next = run(profile.exec(), "next-instruction");
    assert_eq!(next.code, 0, "{}", next.line);
}

/// SIGINT while a teammate works: its task is stopped, and the run in which
/// Main would read that is cancelled, not left to take its turn.
#[tokio::test]
async fn a_signal_stops_a_team_and_the_run_the_stop_wakes() {
    let (command, marker) = endless_command();
    let main_requests = AtomicUsize::new(0);
    let server = provider(move |body| {
        if !body.contains(MAIN_INSTRUCTION) {
            return calls("bash_exec", &[json!({ "command": command })]);
        }
        match main_requests.fetch_add(1, Ordering::SeqCst) {
            0 => {
                let task = json!({
                    "workspaceAgentId": TEAMMATE,
                    "title": "task",
                    "instructions": "teammate-instruction",
                });
                calls("workspace_assignTask", &[task])
            }
            1 => says("assigned"),
            // Main, woken by the stop: slower than the cleanup limit.
            _ => {
                std::thread::sleep(Duration::from_secs(30));
                says("too late")
            }
        }
    });
    let profile = Profile::new(&server.url);
    add_teammate(&profile, "conn");

    let ended = run_and(profile.exec(), MAIN_INSTRUCTION, |pid| {
        interrupt("-INT", pid, &marker);
    });

    assert_stopped(&profile, &ended, 130, &marker).await;
    let tasks: Vec<String> = profile.rows("SELECT status FROM workspace_tasks").await;
    assert_eq!(tasks, ["stopped"]);
    let session = ended.line["session_id"].as_str().unwrap();
    let last_run: Vec<String> = profile
        .rows(&format!(
            "SELECT status FROM assistant_runs WHERE session_id = '{session}' \
             ORDER BY started_at DESC, id DESC LIMIT 1"
        ))
        .await;
    assert_eq!(last_run, ["cancelled"], "Main's last run");
}
