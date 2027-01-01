//! Fixtures shared by the tests that run CLAI as a process: a provider on this
//! computer and a disposable profile.
#![allow(dead_code, reason = "each test file uses its own part")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use clai_lib::{workspace_config, AppConfig, WorkspaceConfig};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use tempfile::TempDir;

pub const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
pub const OTHER_WORKSPACE: &str = "33333333-3333-4333-8333-333333333333";
/// What the provider reports for each request.
pub const INPUT_TOKENS: i64 = 7;
pub const OUTPUT_TOKENS: i64 = 3;

/// An OpenAI-compatible server on this computer.
pub struct Provider {
    pub url: String,
    pub requests: Arc<AtomicUsize>,
}

/// A provider that answers each request, given its body, with what `answer`
/// returns.
pub fn provider(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> Provider {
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
pub fn reply(delta: Value, finish: &str) -> String {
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
pub fn says(text: &str) -> String {
    reply(json!({ "role": "assistant", "content": text }), "stop")
}

/// A reply that calls `tool` once per element of `arguments`.
pub fn calls(tool: &str, arguments: &[Value]) -> String {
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

/// A disposable profile: `CLAI_HOME` with one workspace whose Main uses the
/// connection `conn`, and a second, equal workspace. It lies inside the home
/// directory its program is given and outside `/tmp`: with
/// its default network mode the sandbox runs no command for a workspace
/// elsewhere. Its folders have short names: the sandbox's proxy listens on a
/// socket beside the workspaces, and a socket's path holds 107 bytes.
pub struct Profile {
    pub dir: TempDir,
}

impl Profile {
    pub fn new(url: &str) -> Self {
        Self::new_in(
            tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
            url,
        )
    }

    pub fn new_in(dir: TempDir, url: &str) -> Self {
        let profile = Self { dir };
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
            let mut config = WorkspaceConfig::new(id.into(), id.into(), 1, format!("main-{id}"));
            let main = config.main_agent.as_mut().unwrap();
            // The default grant names the test runner's home, before the
            // child gets its disposable one.
            main.execution.filesystem.extra_paths.clear();
            main.provider_connection_ids = vec!["conn".into()];
            workspace_config::save(&profile.root(id), &config).unwrap();
        }
        profile
    }

    /// `CLAI_HOME`.
    pub fn home(&self) -> PathBuf {
        self.dir.path().join("p")
    }

    pub fn root(&self, workspace_id: &str) -> PathBuf {
        self.home().join("w").join(workspace_id)
    }

    pub fn config_path(&self) -> PathBuf {
        self.home().join("config.json")
    }

    /// Rewrites the profile's `config.json`, in the form the app saves.
    pub fn edit_config(&self, edit: impl FnOnce(&mut Value)) {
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

    pub fn edit_workspace(&self, edit: impl FnOnce(&mut WorkspaceConfig)) {
        let root = self.root(WORKSPACE);
        let mut config = workspace_config::load(&root).unwrap();
        edit(&mut config);
        workspace_config::save(&root, &config).unwrap();
    }

    pub fn database(&self, workspace_id: &str) -> PathBuf {
        workspace_config::data_path(&self.root(workspace_id))
    }

    /// One value per row of `sql` in the workspace's database.
    pub async fn rows<T>(&self, sql: &str) -> Vec<T>
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
    {
        self.rows_in(WORKSPACE, sql).await
    }

    pub async fn rows_in<T>(&self, workspace_id: &str, sql: &str) -> Vec<T>
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
    {
        let options = SqliteConnectOptions::new().filename(self.database(workspace_id));
        let pool = SqlitePool::connect_with(options).await.unwrap();
        let rows = sqlx::query_scalar(sql).fetch_all(&pool).await.unwrap();
        pool.close().await;
        rows
    }
}
