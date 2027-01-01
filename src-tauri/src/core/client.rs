//! A client of the core's process: sends requests and receives events.

use std::collections::VecDeque;
use std::io;
use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};

use super::connection::{self, Stream};

pub struct Client<S = Stream> {
    read: BufReader<ReadHalf<S>>,
    write: WriteHalf<S>,
    last_id: u64,
    /// The part of the next line that arrived.
    line: Vec<u8>,
    /// The events that arrived while a reply was awaited.
    events: VecDeque<Event>,
}

/// An engine event, by the name and with the payload the window gets.
#[derive(Debug)]
pub struct Event {
    pub name: String,
    /// JSON text.
    pub payload: String,
}

/// Why a request failed; the connection still works.
#[derive(Debug, Deserialize)]
pub struct RequestError {
    pub code: i64,
    pub message: String,
    /// The method's own error, as the window gets it.
    pub data: Option<Value>,
}

/// A reply or an event.
#[derive(Deserialize)]
struct Message {
    id: Option<u64>,
    /// `None` for the result `null` too.
    result: Option<Box<RawValue>>,
    error: Option<RequestError>,
    method: Option<String>,
    params: Option<Box<RawValue>>,
}

impl Client {
    /// Connects to the core of the profile at `home`.
    pub async fn connect(home: &Path) -> io::Result<Self> {
        connection::open(home).await.map(Self::new)
    }
}

impl<S: AsyncRead + AsyncWrite> Client<S> {
    pub(super) fn new(stream: S) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            read: BufReader::new(read),
            write,
            last_id: 0,
            line: Vec::new(),
            events: VecDeque::new(),
        }
    }

    /// Calls a method and returns its result as the JSON text the core sent.
    /// The outer error is a lost connection. Not to be given up halfway: the
    /// request may be sent in part.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> io::Result<Result<String, RequestError>> {
        self.last_id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params });
        self.send_line(&request.to_string()).await?;
        loop {
            let message = self.receive().await?;
            // An error with no id is about a request the core could not read:
            // the one that waits here.
            let unread = message.id.is_none() && message.error.is_some();
            if unread || message.id == Some(self.last_id) {
                return Ok(match message.error {
                    Some(error) => Err(error),
                    None => Ok(message
                        .result
                        .map_or_else(|| "null".to_string(), |result| result.get().to_string())),
                });
            }
            self.events.extend(event(message));
        }
    }

    /// The next event. The core sends them from the first request on. A wait
    /// that is given up loses nothing.
    pub async fn event(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(event);
            }
            let message = self.receive().await?;
            self.events.extend(event(message));
        }
    }

    pub(super) async fn send_line(&mut self, line: &str) -> io::Result<()> {
        self.write.write_all(line.as_bytes()).await?;
        self.write.write_all(b"\n").await
    }

    pub(super) async fn receive_line(&mut self) -> io::Result<String> {
        self.read.read_until(b'\n', &mut self.line).await?;
        if !self.line.ends_with(b"\n") {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        String::from_utf8(std::mem::take(&mut self.line))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    async fn receive(&mut self) -> io::Result<Message> {
        Ok(serde_json::from_str(&self.receive_line().await?)?)
    }
}

fn event(message: Message) -> Option<Event> {
    Some(Event {
        name: message.method?,
        payload: message.params?.get().to_string(),
    })
}
