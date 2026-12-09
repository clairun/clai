//! Server-sent events framing shared by the API providers.

use futures::stream::{Stream, StreamExt};

use super::types::ProviderError;

type Bytes = axum::body::Bytes;

/// One event: its lines up to the blank line that ends it, or at EOF the
/// rest of the body without surrounding whitespace.
#[derive(Debug, PartialEq)]
pub(super) struct SseEvent {
    text: String,
    at_eof: bool,
}

impl SseEvent {
    pub(super) fn new(text: impl Into<String>, at_eof: bool) -> Self {
        Self {
            text: text.into(),
            at_eof,
        }
    }

    /// Whether the body ended before a blank line closed this event.
    pub(super) fn at_eof(&self) -> bool {
        self.at_eof
    }

    /// The event's lines without their `\n` or `\r\n` endings.
    pub(super) fn lines(&self) -> impl Iterator<Item = &str> {
        self.text.lines()
    }

    /// The values of the event's `data:` fields, as sent.
    pub(super) fn data_fields(&self) -> impl Iterator<Item = &str> {
        self.lines().filter_map(|line| line.strip_prefix("data:"))
    }

    /// The `data:` fields joined by newlines, as the SSE format assembles an
    /// event's payload; `None` when the event has none.
    pub(super) fn data(&self) -> Option<String> {
        let mut fields = self
            .data_fields()
            .map(|field| field.strip_prefix(' ').unwrap_or(field));
        let first = fields.next()?.to_owned();
        Some(fields.fold(first, |mut data, field| {
            data.push('\n');
            data.push_str(field);
            data
        }))
    }

    /// At EOF, the last line when the body ended before its line ending.
    pub(super) fn unterminated_line(&self) -> Option<&str> {
        if !self.at_eof || self.text.ends_with('\n') {
            return None;
        }
        let line = self.text.rsplit('\n').next().unwrap_or_default();
        Some(line.strip_suffix('\r').unwrap_or(line))
    }
}

/// Splits a response body into events at the earliest blank line, before
/// decoding UTF-8, so a transport chunk may end at any byte. At EOF the
/// remainder is the final event unless it is only whitespace.
pub(super) fn sse_events(
    body: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
) -> impl Stream<Item = Result<SseEvent, ProviderError>> + Send {
    let state = Some((body.boxed(), Vec::new()));
    futures::stream::unfold(state, |state| async move {
        let (mut body, mut buf) = state?;
        loop {
            if let Some((end, blank_line)) = find_blank_line(&buf) {
                let frame = buf[..end].to_vec();
                buf.drain(..end + blank_line);
                return Some(match String::from_utf8(frame) {
                    Ok(text) => (Ok(SseEvent::new(text, false)), Some((body, buf))),
                    Err(e) => (
                        Err(ProviderError::RequestFailed(format!(
                            "Invalid UTF-8 in SSE frame: {}",
                            e
                        ))),
                        None,
                    ),
                });
            }
            match body.next().await {
                Some(Ok(bytes)) => buf.extend_from_slice(bytes.as_ref()),
                Some(Err(e)) => {
                    return Some((Err(ProviderError::stream_interrupted(e.to_string())), None));
                }
                None => {
                    let event = match String::from_utf8(buf) {
                        Ok(rest) => Ok(final_event(&rest)?),
                        Err(e) if e.utf8_error().error_len().is_none() => {
                            Err(ProviderError::incomplete_stream())
                        }
                        Err(e) => Err(ProviderError::RequestFailed(format!(
                            "Invalid UTF-8 in trailing SSE buffer: {}",
                            e
                        ))),
                    };
                    return Some((event, None));
                }
            }
        }
    })
    .fuse()
}

/// The rest of the body at EOF without surrounding whitespace, as both
/// providers trimmed it, keeping one line ending when its last line had a
/// `\n`, so a complete last line stays distinct from a cut one.
fn final_event(rest: &str) -> Option<SseEvent> {
    let text = rest.trim();
    if text.is_empty() {
        return None;
    }
    let ended = rest[rest.trim_end().len()..].contains('\n');
    let ending = if ended { "\n" } else { "" };
    Some(SseEvent::new(format!("{text}{ending}"), true))
}

/// The earliest blank line: two line endings in a row, each `\n` or
/// `\r\n`. Returns where the event ends and the length of the line endings.
fn find_blank_line(buf: &[u8]) -> Option<(usize, usize)> {
    const BLANK_LINES: [&[u8]; 4] = [b"\r\n\r\n", b"\r\n\n", b"\n\r\n", b"\n\n"];
    (0..buf.len()).find_map(|pos| {
        BLANK_LINES
            .into_iter()
            .find(|blank| buf[pos..].starts_with(blank))
            .map(|blank| (pos, blank.len()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::providers::failure::FailureKind;

    /// Every blank-line form, comments and other fields, a multiline
    /// payload, a multi-byte character and an unterminated final event.
    const BODY: &str = "event: a\ndata: 1\ndata: 2\n\ndata: €\r\n\r\n: keep-alive\r\ndata: x\n\r\nid: 7\ndata: y\r\n\ndata: tail";

    fn expected() -> Vec<SseEvent> {
        vec![
            SseEvent::new("event: a\ndata: 1\ndata: 2", false),
            SseEvent::new("data: €", false),
            SseEvent::new(": keep-alive\r\ndata: x", false),
            SseEvent::new("id: 7\ndata: y", false),
            SseEvent::new("data: tail", true),
        ]
    }

    async fn frame(chunks: Vec<&[u8]>) -> Vec<SseEvent> {
        let chunks: Vec<_> = chunks
            .into_iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        sse_events(futures::stream::iter(chunks))
            .map(|event| event.unwrap())
            .collect()
            .await
    }

    #[tokio::test]
    async fn events_end_at_the_earliest_blank_line_wherever_chunks_split() {
        let body = BODY.as_bytes();
        assert_eq!(frame(vec![body]).await, expected());
        for split in 0..=body.len() {
            let (head, tail) = body.split_at(split);
            assert_eq!(
                frame(vec![head, tail]).await,
                expected(),
                "split at {split}"
            );
        }
        assert_eq!(frame(body.chunks(1).collect()).await, expected());
        let data: Vec<_> = expected().iter().map(SseEvent::data).collect();
        assert_eq!(
            data,
            ["1\n2", "€", "x", "y", "tail"].map(|data| Some(data.to_owned()))
        );
    }

    #[test]
    fn the_earliest_blank_line_ends_an_event() {
        for (buf, blank_line) in [
            (&b"data: 1\r\n\r\ndata: 2\n\n"[..], Some((7, 4))),
            (b"data: 1\n\ndata: 2\r\n\r\n", Some((7, 2))),
            (b"data: 1\n\r\ndata: 2\n\n", Some((7, 3))),
            (b"data: 1\r\n\ndata: 2\r\n\r\n", Some((7, 3))),
            (b"data: 1\r\n\r", None),
            (b"data: 1\r\n", None),
            (b"data: 1\n\r", None),
        ] {
            assert_eq!(find_blank_line(buf), blank_line, "{buf:?}");
        }
    }

    #[test]
    fn data_fields_join_with_newlines() {
        let event = SseEvent::new("data:a\nevent: e\ndata: b\r\ndata:  c\ndata", false);
        assert_eq!(event.data().as_deref(), Some("a\nb\n c"));
        let empty_fields = SseEvent::new("data:\ndata: a\ndata: \ndata:b", false);
        assert_eq!(empty_fields.data().as_deref(), Some("\na\n\nb"));
        assert_eq!(SseEvent::new("data:", false).data().as_deref(), Some(""));
        assert_eq!(SseEvent::new("event: ping\n: comment", false).data(), None);
    }

    #[test]
    fn only_a_final_line_without_its_ending_is_unterminated() {
        for (text, at_eof, line) in [
            ("dat", true, Some("dat")),
            ("dat\r", true, Some("dat")),
            ("data: x\r\ndat", true, Some("dat")),
            ("dat\n", true, None),
            ("dat\r\n", true, None),
            ("dat", false, None),
        ] {
            assert_eq!(
                SseEvent::new(text, at_eof).unterminated_line(),
                line,
                "{text:?}"
            );
        }
    }

    /// The final event is trimmed, yet a last line that ended with the body
    /// is still told apart from one that had its line ending.
    #[tokio::test]
    async fn the_final_event_is_trimmed_but_keeps_its_last_line_ending() {
        for (rest, last) in [
            ("", None),
            (" \r\n\t", None),
            (" dat", Some(("dat", Some("dat")))),
            ("\r\n dat \t", Some(("dat", Some("dat")))),
            ("dat\r", Some(("dat", Some("dat")))),
            (" dat\n", Some(("dat\n", None))),
            ("dat \r\n ", Some(("dat\n", None))),
            (
                " event: x\ndata: {} ",
                Some(("event: x\ndata: {}", Some("data: {}"))),
            ),
        ] {
            let body = format!("data: 1\n\n{rest}");
            let events = frame(vec![body.as_bytes()]).await;
            let found: Vec<_> = events
                .iter()
                .map(|event| (event.text.as_str(), event.unterminated_line()))
                .collect();
            let mut expected = vec![("data: 1", None)];
            expected.extend(last);
            assert_eq!(found, expected, "{rest:?}");
        }
    }

    #[tokio::test]
    async fn invalid_utf8_fails_and_a_cut_character_at_eof_is_incomplete() {
        let read = |body: &'static [u8]| {
            sse_events(futures::stream::iter([Ok(Bytes::from_static(body))])).collect::<Vec<_>>()
        };
        assert!(matches!(read(b"data: \xff\n\n").await.as_slice(),
            [Err(ProviderError::RequestFailed(message))] if message.contains("SSE frame")));
        assert!(matches!(read(b"data: \xff").await.as_slice(),
            [Err(ProviderError::RequestFailed(message))] if message.contains("trailing")));
        assert!(matches!(read(b"data: \xe2\x82").await.as_slice(),
            [Err(error)] if error.kind() == Some(FailureKind::Transient)));
    }
}
