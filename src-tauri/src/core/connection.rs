//! The core's connection to its clients on this computer: JSON-RPC 2.0, one
//! message per line, over a Unix socket or a Windows named pipe. A client
//! sends requests; it gets their replies and, from its first request on, every
//! engine event as a notification with the name and payload the window gets.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::methods::{self, Core};
use crate::assistant::approvals::permissions::AttentionUpdate;
use crate::assistant::events::ASSISTANT_EVENT_NAME;
use crate::assistant::host::{
    ApprovalKind, ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest,
};
use crate::desktop_host::event_names;

/// The longest request, in bytes: a message with its pictures.
const MAX_REQUEST: usize = 64 * 1024 * 1024;
/// How many messages may wait for a client to read them. A client with more
/// waiting is disconnected: the engine never waits for one.
const MAX_WAITING: usize = 1024;
/// The pause after the system refused a new connection.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INTERNAL_ERROR: i32 = -32603;
/// The method answered with an error, which is in `data`.
const METHOD_FAILED: i32 = -32000;

/// The connected clients: the host of a core with no window.
#[derive(Default)]
pub struct Clients(Mutex<Vec<ClientQueue>>);

/// The lines waiting for one client.
#[derive(Clone)]
struct ClientQueue {
    lines: mpsc::Sender<Arc<str>>,
    fell_behind: CancellationToken,
}

impl ClientQueue {
    fn enqueue(&self, line: Arc<str>) -> bool {
        let queued = self.lines.try_send(line).is_ok();
        if !queued {
            self.fell_behind.cancel();
        }
        queued
    }
}

impl Clients {
    /// Also forgets those that are gone, as there may be no event for long.
    fn add(&self, client: ClientQueue) {
        let mut clients = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        clients.retain(|client| !client.lines.is_closed());
        clients.push(client);
    }

    /// Queues the event for every client and forgets those that are gone or
    /// too far behind.
    fn send(&self, name: &str, payload: impl Serialize) -> Result<(), String> {
        let payload = serde_json::to_string(&payload)
            .map_err(|error| format!("Failed to send {name}: {error}"))?;
        let line: Arc<str> =
            format!("{{\"jsonrpc\":\"2.0\",\"method\":\"{name}\",\"params\":{payload}}}\n").into();
        let mut clients = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        clients.retain(|client| client.enqueue(line.clone()));
        Ok(())
    }

    fn send_attention(
        &self,
        kind: ApprovalKind,
        workspace_id: Option<&str>,
        pending_count: u32,
    ) -> Result<(), String> {
        let update = AttentionUpdate {
            workspace_id: workspace_id.map(str::to_string),
            pending_count,
        };
        self.send(event_names(kind).attention, update)
    }
}

impl EngineHost for Clients {
    fn publish(&self, event: EngineEvent<'_>) -> Result<(), String> {
        match event {
            EngineEvent::Conversation(envelope) => self.send(ASSISTANT_EVENT_NAME, envelope),
            EngineEvent::ApprovalRequested { request, pending } => {
                let kind = request.kind();
                let name = event_names(kind).requested;
                match request {
                    ApprovalRequest::Permission(request) => self.send(name, request),
                    ApprovalRequest::PathGrant(request) => self.send(name, request),
                    ApprovalRequest::NetworkAccess(request) => self.send(name, request),
                }?;
                self.send_attention(kind, request.workspace_id(), pending)
            }
            EngineEvent::ApprovalResolved {
                kind,
                request_id,
                workspace_id,
                pending,
            } => {
                let payload = json!({ "requestId": request_id });
                self.send(event_names(kind).resolved, payload)?;
                self.send_attention(kind, workspace_id, pending)
            }
        }
    }

    /// Also with no client: the request waits and is listed to the next one.
    fn route_request(&self, _request: UserRequest<'_>) -> RequestRoute {
        RequestRoute::AskUser
    }
}

/// `params` are by name only; [`methods::call`] refuses anything else.
#[derive(Deserialize)]
struct Request {
    jsonrpc: String,
    id: Value,
    method: String,
    #[serde(default = "no_params")]
    params: Value,
}

fn no_params() -> Value {
    json!({})
}

/// The request on `line`, or the reply that refuses it.
fn parse(line: &[u8]) -> Result<Request, String> {
    let invalid = |id: &Value, message: &str| error_reply(id, INVALID_REQUEST, message, None);
    let line: Value = serde_json::from_slice(line)
        .map_err(|error| error_reply(&Value::Null, PARSE_ERROR, &error.to_string(), None))?;
    // Serde would also take an array, as the fields in their order.
    if !line.is_object() {
        return Err(invalid(&Value::Null, "expected an object"));
    }
    let request: Request =
        serde_json::from_value(line).map_err(|error| invalid(&Value::Null, &error.to_string()))?;
    if !(request.id.is_string() || request.id.is_number()) {
        return Err(invalid(&Value::Null, "expected a string or a number as id"));
    }
    if request.jsonrpc != "2.0" {
        return Err(invalid(&request.id, "expected jsonrpc 2.0"));
    }
    Ok(request)
}

fn error_reply(id: &Value, code: i32, message: &str, data: Option<Value>) -> String {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": id, "error": error })
    )
}

/// Runs the method and returns its reply. The result is the method's own
/// text: through a `Value` its fields would be sorted.
async fn answer(core: &Core, request: Request) -> String {
    let Request { id, method, .. } = &request;
    let Some(reply) = methods::call(core, method, &request.params) else {
        let message = format!("no method `{method}`");
        return error_reply(id, METHOD_NOT_FOUND, &message, None);
    };
    match reply.await {
        Ok(result) => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n"),
        Err(error) => error_reply(id, METHOD_FAILED, "the method failed", Some(error)),
    }
}

/// The reply `answer` gives, or an error when it panics: the client waits for
/// one.
async fn or_panicked(id: Value, answer: impl Future<Output = String>) -> String {
    AssertUnwindSafe(answer)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| error_reply(&id, INTERNAL_ERROR, "the method panicked", None))
}

/// Serves one client until it leaves, falls behind or sends a request that is
/// too long. Its requests run side by side, as the window's do, and one that
/// started runs to its end without it.
async fn serve(stream: impl AsyncRead + AsyncWrite, core: Core, clients: Arc<Clients>) {
    let (read, mut write) = tokio::io::split(stream);
    let (lines, mut waiting) = mpsc::channel::<Arc<str>>(MAX_WAITING);
    let client = ClientQueue {
        lines,
        fell_behind: CancellationToken::new(),
    };
    let write_lines = async {
        while let Some(line) = waiting.recv().await {
            if write.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = client.fell_behind.cancelled() => {}
        () = write_lines => {}
        () = read_requests(read, &core, &clients, &client) => {}
    }
    // The reader can fill the queue and return in the same poll.
    if client.fell_behind.is_cancelled() {
        tracing::warn!("Disconnecting a client that fell behind");
    }
}

async fn read_requests(
    read: impl AsyncRead + Unpin,
    core: &Core,
    clients: &Clients,
    client: &ClientQueue,
) {
    let mut read = BufReader::new(read);
    let mut receives_events = false;
    loop {
        let mut line = Vec::new();
        let mut limited = (&mut read).take(MAX_REQUEST as u64 + 1);
        if limited.read_until(b'\n', &mut line).await.is_err() || !line.ends_with(b"\n") {
            if line.len() > MAX_REQUEST {
                tracing::warn!("Disconnected a client whose request is over {MAX_REQUEST} bytes");
            }
            return;
        }
        let request = match parse(&line) {
            Ok(request) => request,
            Err(reply) => {
                if !client.enqueue(reply.into()) {
                    return;
                }
                continue;
            }
        };
        if !receives_events {
            clients.add(client.clone());
            receives_events = true;
        }
        let (core, client) = (core.clone(), client.clone());
        tokio::spawn(async move {
            let reply = or_panicked(request.id.clone(), answer(&core, request)).await;
            client.enqueue(reply.into());
        });
    }
}

#[cfg(unix)]
pub use unix::{accept, bind, open, Stream};

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::PathBuf;

    use tokio::net::{UnixDatagram, UnixListener, UnixStream};

    use super::*;
    use crate::assistant::sandbox::filesystem::RUN_DIR;

    pub type Stream = UnixStream;

    fn socket(home: &Path) -> PathBuf {
        home.join(RUN_DIR).join("core.sock")
    }

    /// Listens for the clients of the profile at `home`, whose lock the caller
    /// holds. One that connects waits for [`accept`].
    pub fn bind(home: &Path) -> io::Result<UnixListener> {
        let socket = socket(home);
        if stale(&socket) {
            // If removal fails, bind reports the occupied path below.
            let _ = std::fs::remove_file(&socket);
        }
        UnixListener::bind(&socket)
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", socket.display())))
    }

    // A nonblocking datagram connect never joins a stream listener's
    // queue, even when full. A live stream gives EPROTOTYPE, a live
    // datagram succeeds. Preserve the name on any ambiguous error.
    fn stale(socket: &Path) -> bool {
        let Ok(entry) = std::fs::symlink_metadata(socket) else {
            return false;
        };
        if !entry.file_type().is_socket() {
            return false;
        }
        let Ok(probe) = UnixDatagram::unbound() else {
            return false;
        };
        probe
            .connect(socket)
            .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
            && std::fs::symlink_metadata(socket)
                .is_ok_and(|now| now.dev() == entry.dev() && now.ino() == entry.ino())
    }

    pub async fn accept(listener: UnixListener, core: Core, clients: Arc<Clients>) -> Infallible {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let own = unsafe { libc::geteuid() };
        loop {
            match listener.accept().await {
                Ok((stream, _)) => match stream.peer_cred() {
                    Ok(peer) if peer.uid() == own => {
                        tokio::spawn(serve(stream, core.clone(), clients.clone()));
                    }
                    peer => tracing::warn!(?peer, "Refused a client that is not the core's user"),
                },
                Err(error) => {
                    tracing::warn!("Could not accept a client: {error}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }

    pub async fn open(home: &Path) -> io::Result<Stream> {
        UnixStream::connect(socket(home)).await
    }
}

#[cfg(windows)]
pub use windows::{accept, bind, open, Stream};

#[cfg(windows)]
mod windows {
    use std::fmt::Write;
    use std::time::Instant;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED,
    };

    use super::*;

    pub type Stream = NamedPipeClient;

    /// How long a client tries a busy pipe: longer than a core takes to start.
    const BUSY_LIMIT: Duration = Duration::from_secs(30);
    const BUSY_RETRY: Duration = Duration::from_millis(50);

    /// The pipe of the profile: its full path, with every character but
    /// letters and digits as its code, since a pipe's name holds no `\`.
    fn pipe(home: &Path) -> io::Result<String> {
        let mut name = String::from(r"\\.\pipe\clai-");
        for character in home.canonicalize()?.to_string_lossy().chars() {
            if character.is_alphanumeric() {
                name.push(character);
            } else {
                let _ = write!(name, "-{:x}-", u32::from(character));
            }
        }
        Ok(name)
    }

    /// Another user of this computer may open the pipe but, by its default
    /// access, only to read, and [`serve`] sends nothing before a request.
    fn create(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(name)
    }

    /// Listens for the clients of the profile at `home`, whose lock the caller
    /// holds. One that connects waits for [`accept`].
    pub fn bind(home: &Path) -> io::Result<(String, NamedPipeServer)> {
        let name = pipe(home)?;
        let server = create(&name, true)?;
        Ok((name, server))
    }

    pub async fn accept(
        (name, mut server): (String, NamedPipeServer),
        core: Core,
        clients: Arc<Clients>,
    ) -> Infallible {
        loop {
            let connected = server.connect().await;
            // Each instance serves one client: the next one waits before this
            // one is handed over.
            let next = loop {
                match create(&name, false) {
                    Ok(next) => break next,
                    Err(error) => {
                        tracing::warn!("Could not wait for a client: {error}");
                        tokio::time::sleep(ACCEPT_RETRY).await;
                    }
                }
            };
            let stream = std::mem::replace(&mut server, next);
            match connected {
                Ok(()) => {
                    tokio::spawn(serve_pipe(stream, core.clone(), clients.clone()));
                }
                Err(error) => tracing::warn!("Could not accept a client: {error}"),
            }
        }
    }

    async fn serve_pipe(mut stream: NamedPipeServer, core: Core, clients: Arc<Clients>) {
        serve(&mut stream, core, clients).await;
        // Mio keeps pending writes alive after drop, even when the reader
        // ended the connection. The peer may also have left on its own.
        if let Err(error) = stream.disconnect() {
            if !matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
            ) {
                tracing::warn!("Could not disconnect a pipe: {error}");
            }
        }
    }

    /// Until [`accept`] has made the next instance, a second client finds the
    /// pipe busy. On Unix it waits in the socket's queue instead.
    pub async fn open(home: &Path) -> io::Result<Stream> {
        let name = pipe(home)?;
        let started = Instant::now();
        loop {
            match ClientOptions::new().open(&name) {
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && started.elapsed() < BUSY_LIMIT =>
                {
                    tokio::time::sleep(BUSY_RETRY).await;
                }
                opened => return opened,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;

    use super::*;
    use crate::assistant::approvals::network_access;
    use crate::assistant::approvals::path_grants::{PathGrantAttentionUpdate, PathGrantRequest};
    use crate::assistant::approvals::permissions::PermissionRequest;
    use crate::assistant::events::{AssistantEventEnvelope, AssistantUiEvent};
    use crate::commands::path_grants::approval_destination_tests::Fixture;
    use crate::config::FilesystemPathAccess;
    use crate::core::client::{Client, Event};

    struct Served {
        _fixture: Fixture,
        core: Core,
        clients: Arc<Clients>,
    }

    impl Served {
        fn new() -> Self {
            let fixture = Fixture::new();
            let clients = Arc::new(Clients::default());
            let core = Core {
                state: fixture.state.clone(),
                host: clients.clone(),
            };
            Self {
                _fixture: fixture,
                core,
                clients,
            }
        }

        fn connect(&self) -> Client<DuplexStream> {
            let (near, far) = tokio::io::duplex(4096);
            tokio::spawn(serve(far, self.core.clone(), self.clients.clone()));
            Client::new(near)
        }

        /// A client that gets events.
        async fn listener(&self) -> Client<DuplexStream> {
            let mut client = self.connect();
            let reply = client.call("app_live_run_count", json!({})).await;
            reply.unwrap().unwrap();
            client
        }

        fn publish(&self, number: usize) {
            let event = conversation(number);
            let published = self.clients.publish(EngineEvent::Conversation(&event));
            published.unwrap();
        }
    }

    fn conversation(number: usize) -> AssistantEventEnvelope {
        AssistantEventEnvelope {
            session_id: "session".to_string(),
            run_id: None,
            workspace_id: "ws".to_string(),
            timestamp: 1,
            event: AssistantUiEvent::AskUserResolved {
                pending_id: number.to_string(),
            },
        }
    }

    async fn bounded<T>(work: impl Future<Output = T>) -> T {
        let limit = Duration::from_secs(60);
        tokio::time::timeout(limit, work).await.expect("in time")
    }

    async fn next(client: &mut Client<DuplexStream>) -> Event {
        bounded(client.event()).await.unwrap()
    }

    /// The reply to `line`, sent as it is.
    async fn raw(client: &mut Client<DuplexStream>, line: &str) -> Value {
        client.send_line(line).await.unwrap();
        let reply = bounded(client.receive_line()).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    #[tokio::test]
    async fn a_line_that_is_no_known_request_gets_an_error() {
        let served = Served::new();
        let mut client = served.connect();
        for (line, code, id) in [
            ("{", PARSE_ERROR, json!(null)),
            ("", PARSE_ERROR, json!(null)),
            ("[]", INVALID_REQUEST, json!(null)),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"app_live_run_count","params":null}"#,
                METHOD_FAILED,
                json!(1),
            ),
            (r#"["2.0",1,"m",{}]"#, INVALID_REQUEST, json!(null)),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"m"}"#,
                INVALID_REQUEST,
                json!(null),
            ),
            (
                r#"{"jsonrpc":"2.0","id":{"a":1},"method":"m"}"#,
                INVALID_REQUEST,
                json!(null),
            ),
            (
                r#"{"jsonrpc":"2.0","method":"m"}"#,
                INVALID_REQUEST,
                json!(null),
            ),
            (
                r#"{"jsonrpc":"1.0","id":4,"method":"m"}"#,
                INVALID_REQUEST,
                json!(4),
            ),
            (
                r#"{"jsonrpc":"2.0","id":"a","method":"m"}"#,
                METHOD_NOT_FOUND,
                json!("a"),
            ),
        ] {
            let reply = raw(&mut client, line).await;
            assert_eq!(reply["error"]["code"], code, "{line}: {reply}");
            assert_eq!(reply["id"], id, "{line}: {reply}");
            assert_eq!(reply["jsonrpc"], "2.0");
        }
    }

    #[tokio::test]
    async fn omitted_params_count_as_none_given() {
        let served = Served::new();
        let mut client = served.connect();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"app_live_run_count"}"#;
        let reply = raw(&mut client, line).await;
        assert_eq!(reply["id"], 1, "{reply}");
        // Other tests in this process may have live runs.
        assert!(reply["result"].is_u64(), "{reply}");
    }

    #[tokio::test]
    async fn a_method_that_panics_answers_with_an_error() {
        let reply = or_panicked(json!(7), async { panic!("expected by this test") }).await;
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], INTERNAL_ERROR);
    }

    #[test]
    fn a_new_client_takes_the_place_of_those_that_left() {
        let clients = Clients::default();
        let connect = || {
            let (lines, waiting) = mpsc::channel(1);
            let fell_behind = CancellationToken::new();
            clients.add(ClientQueue { lines, fell_behind });
            waiting
        };
        let _stays = connect();
        drop(connect());
        let _new = connect();
        assert_eq!(clients.0.lock().unwrap().len(), 2);
    }

    /// Both connect before the core accepts any, as while it starts.
    #[tokio::test]
    async fn two_clients_that_come_while_the_core_starts_are_served() {
        let served = Served::new();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("run")).unwrap();
        let listener = bind(home.path()).unwrap();
        let ask = async || {
            let mut client = Client::connect(home.path()).await.unwrap();
            let reply = client.call("app_live_run_count", json!({})).await;
            reply.unwrap().unwrap();
        };

        bounded(async {
            tokio::select! {
                biased;
                _ = async { tokio::join!(ask(), ask()) } => {}
                never = accept(listener, served.core.clone(), served.clients.clone()) => {
                    match never {}
                }
            }
        })
        .await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn overflow_disconnects_a_pipe_with_a_pending_write() {
        // Parse errors enqueue directly in the reader, which returns on overflow.
        check_pending_write(&b"{\n".repeat(MAX_WAITING + 2), true).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_oversized_request_disconnects_a_pipe_with_a_pending_write() {
        let mut line = vec![b'x'; MAX_REQUEST + 2];
        line[MAX_REQUEST + 1] = b'\n';
        check_pending_write(&line, false).await;
    }

    #[cfg(windows)]
    async fn check_pending_write(requests: &[u8], overflow: bool) {
        use windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED;

        let served = Served::new();
        let home = tempfile::tempdir().unwrap();
        let listener = bind(home.path()).unwrap();
        let accepting = tokio::spawn(accept(
            listener,
            served.core.clone(),
            served.clients.clone(),
        ));
        let mut stalled = bounded(open(home.path())).await.unwrap();
        let method = "app_live_run_count";
        bounded(Client::new(&mut stalled).call(method, json!({})))
            .await
            .unwrap()
            .unwrap();
        let queue = served.clients.0.lock().unwrap()[0].clone();
        let mut reading = bounded(Client::connect(home.path())).await.unwrap();

        // Larger than both the pipe and Mio's read-ahead. Wait for data to
        // arrive without draining it, so the server has a pending write.
        served
            .clients
            .send("large", "x".repeat(1024 * 1024))
            .unwrap();
        assert_eq!(bounded(stalled.read_u8()).await.unwrap(), b'{');
        bounded(stalled.write_all(requests)).await.unwrap();
        bounded(queue.lines.closed()).await;
        assert_eq!(queue.fell_behind.is_cancelled(), overflow);
        let error = bounded(stalled.write(b"x")).await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(ERROR_PIPE_NOT_CONNECTED as i32));
        bounded(reading.call(method, json!({})))
            .await
            .unwrap()
            .unwrap();
        accepting.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_stale_socket_is_removed_from_the_sockets_place() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("run/core.sock");
        std::fs::create_dir(home.path().join("run")).unwrap();
        std::fs::write(&path, "kept").unwrap();
        let error = bind(home.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");

        std::fs::remove_file(&path).unwrap();
        drop(bind(home.path()).unwrap());
        assert!(path.exists(), "a closed socket stays");
        let stale = home.path().join("stale");
        std::fs::rename(&path, &stale).unwrap();
        std::os::unix::fs::symlink(&stale, &path).unwrap();
        bind(home.path()).unwrap_err();
        assert_eq!(std::fs::read_link(&path).unwrap(), stale);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(stale, &path).unwrap();
        bind(home.path()).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_listener_keeps_its_name_even_with_a_full_queue() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("run")).unwrap();
        let socket = tokio::net::UnixSocket::new_stream().unwrap();
        socket.bind(home.path().join("run/core.sock")).unwrap();
        let original = socket.listen(1).unwrap();
        bind(home.path()).unwrap_err();

        #[cfg(target_os = "linux")]
        {
            // Linux admits backlog + 1 connections before returning EAGAIN.
            let _first = bounded(open(home.path())).await.unwrap();
            let _second = bounded(open(home.path())).await.unwrap();
            let full = bounded(open(home.path())).await.unwrap_err();
            assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
            bind(home.path()).unwrap_err();
            original.accept().await.unwrap();
            original.accept().await.unwrap();
        }
        let mut client = bounded(open(home.path())).await.unwrap();
        client.write_all(b"x").await.unwrap();
        let (mut stream, _) = bounded(original.accept()).await.unwrap();
        assert_eq!(bounded(stream.read_u8()).await.unwrap(), b'x');
    }

    #[tokio::test]
    async fn an_event_is_not_lost_when_a_wait_ends_halfway_through_it() {
        let (near, mut far) = tokio::io::duplex(4096);
        let mut client = Client::new(near);
        far.write_all(br#"{"method":"name","#).await.unwrap();
        assert!(client.event().now_or_never().is_none());
        far.write_all(b"\"params\":{}}\n").await.unwrap();
        assert_eq!(next(&mut client).await.payload, "{}");
    }

    #[tokio::test]
    async fn a_result_and_an_error_arrive_as_the_method_gave_them() {
        let served = Served::new();
        let mut client = served.connect();

        let method = "provider_connection_list_available";
        let direct = methods::call(&served.core, method, &json!({})).unwrap();
        let direct = direct.await.unwrap();
        let through_value: Value = serde_json::from_str(&direct).unwrap();
        assert_ne!(
            direct,
            through_value.to_string(),
            "the check sees a reordering"
        );
        let result = bounded(client.call(method, json!({}))).await.unwrap();
        assert_eq!(result.unwrap(), direct);

        let params = json!({ "requestId": "gone", "decision": { "kind": "allowOnce" } });
        let failed = bounded(client.call("submit_permission_decision", params)).await;
        let error = failed.unwrap().unwrap_err();
        assert_eq!(error.code, i64::from(METHOD_FAILED));
        let text = "No pending approval with request_id `gone` (already resolved or cleared)";
        assert_eq!(error.data, Some(json!(text)));
    }

    /// Its params are nested deeper than the core reads.
    #[tokio::test]
    async fn a_call_the_core_cannot_read_gets_its_error() {
        let served = Served::new();
        let mut client = served.connect();
        let params = (0..200).fold(json!({}), |inner, _| json!([inner]));

        let reply = bounded(client.call("app_live_run_count", params)).await;

        let error = reply.unwrap().unwrap_err();
        assert_eq!(error.code, i64::from(PARSE_ERROR), "{error:?}");
        let reply = bounded(client.call("app_live_run_count", json!({}))).await;
        reply.unwrap().unwrap();
    }

    #[tokio::test]
    async fn events_start_with_the_first_valid_request() {
        let served = Served::new();
        let mut client = served.connect();
        assert_eq!(raw(&mut client, "{").await["error"]["code"], PARSE_ERROR);
        served.publish(1);

        let reply = bounded(client.call("app_live_run_count", json!({}))).await;
        reply.unwrap().unwrap();
        served.publish(2);

        let expected = serde_json::to_string(&conversation(2)).unwrap();
        assert_eq!(next(&mut client).await.payload, expected);
    }

    #[tokio::test]
    async fn a_request_that_is_too_long_ends_only_its_own_connection() {
        let served = Served::new();
        let mut other = served.listener().await;
        let mut client = served.connect();
        let request = |length: usize| {
            let start = r#"{"jsonrpc":"2.0","id":1,"method":"m","params":""#;
            format!("{start}{}\"}}", "a".repeat(length - start.len() - 2))
        };

        let longest = bounded(raw(&mut client, &request(MAX_REQUEST))).await;
        assert_eq!(longest["error"]["code"], METHOD_NOT_FOUND);
        // The write fails once the core stops reading.
        let _ = bounded(client.send_line(&request(MAX_REQUEST + 1))).await;
        let ended = bounded(client.receive_line()).await.unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::UnexpectedEof);

        served.publish(1);
        next(&mut other).await;
    }

    #[tokio::test(start_paused = true)]
    async fn replies_alone_disconnect_a_stalled_client() {
        let served = Served::new();
        let mut reading = served.listener().await;
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"app_live_run_count"}"#,
            "{",
        ] {
            // Even the first reply cannot fit in the stream. Leave the client
            // open and unread until the server itself ends this connection.
            let (mut stalled, far) = tokio::io::duplex(16);
            let serving = tokio::spawn(serve(far, served.core.clone(), served.clients.clone()));
            let requests = format!("{line}\n").repeat(MAX_WAITING + 2);
            if let Err(error) = bounded(stalled.write_all(requests.as_bytes())).await {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            }
            bounded(serving).await.unwrap();
            let mut received = Vec::new();
            bounded(stalled.read_to_end(&mut received)).await.unwrap();
            assert!(received.len() <= 16);
            let reply = bounded(reading.call("app_live_run_count", json!({}))).await;
            reply.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_is_dropped_and_the_others_go_on() {
        let served = Served::new();
        let mut stalled = served.listener().await;
        let mut reading = served.listener().await;

        let total = 2 * MAX_WAITING;
        for number in 0..total {
            served.publish(number);
            let event = next(&mut reading).await;
            let expected = serde_json::to_string(&conversation(number)).unwrap();
            assert_eq!(event.payload, expected);
        }

        let mut received = 0;
        while bounded(stalled.event()).await.is_ok() {
            received += 1;
        }
        assert!(received < total, "it was never dropped");
    }

    /// The names and payloads of `impl EngineHost for AppHandle`.
    #[tokio::test]
    async fn each_event_has_the_name_and_payload_the_window_gets() {
        let served = Served::new();
        let mut client = served.listener().await;
        let mut expect = async |event: EngineEvent<'_>, expected: Vec<(&str, String)>| {
            served.clients.publish(event).unwrap();
            for (name, payload) in expected {
                let event = next(&mut client).await;
                assert_eq!((event.name.as_str(), event.payload), (name, payload));
            }
        };
        fn text(payload: &impl Serialize) -> String {
            serde_json::to_string(payload).unwrap()
        }

        let envelope = conversation(1);
        let expected = vec![("assistant://event", text(&envelope))];
        expect(EngineEvent::Conversation(&envelope), expected).await;

        let state = &served.core.state;
        let ws = || Some("ws".to_string());
        let permission =
            PermissionRequest::for_agent(state, ws(), None, "git push".into(), Vec::new());
        let path = PathGrantRequest {
            request_id: "path".to_string(),
            workspace_id: ws(),
            agent_id: None,
            agent_name: None,
            requested_path: "/srv".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "test".to_string(),
        };
        let network = network_access::tests::request(Some("ws"), None, "mirror.example.org");
        let attention = |pending_count| {
            text(&AttentionUpdate {
                workspace_id: ws(),
                pending_count,
            })
        };
        // The desktop has a type of its own for path grants.
        let path_attention = text(&PathGrantAttentionUpdate {
            workspace_id: ws(),
            pending_count: 2,
        });
        assert_eq!(path_attention, attention(2));
        for (request, payload, requested, resolved, attended) in [
            (
                ApprovalRequest::Permission(&permission),
                text(&permission),
                "permissions://request",
                "permissions://resolved",
                "permissions://attention",
            ),
            (
                ApprovalRequest::PathGrant(&path),
                text(&path),
                "path-grants://request",
                "path-grants://resolved",
                "path-grants://attention",
            ),
            (
                ApprovalRequest::NetworkAccess(&network),
                text(&network),
                "network-access://request",
                "network-access://resolved",
                "network-access://attention",
            ),
        ] {
            let event = EngineEvent::ApprovalRequested {
                request,
                pending: 2,
            };
            expect(event, vec![(requested, payload), (attended, attention(2))]).await;
            let event = EngineEvent::ApprovalResolved {
                kind: request.kind(),
                request_id: "id",
                workspace_id: Some("ws"),
                pending: 1,
            };
            let payload = r#"{"requestId":"id"}"#.to_string();
            expect(event, vec![(resolved, payload), (attended, attention(1))]).await;
        }
    }
}
