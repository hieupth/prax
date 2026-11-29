//! Incremental SSE framing and the live session event stream.
//!
//! The parser is a byte-level state machine: the gateway's frames may
//! split across TCP chunks anywhere — including inside a UTF-8
//! character or between the CR and LF of one terminator — so complete
//! lines are only extracted once their terminator is fully buffered.
//! The framing follows the WHATWG server-sent events algorithm: CR, LF,
//! and CRLF all terminate a line; a `:` line is a comment; a `field:
//! value` line sets one buffer; an empty line dispatches (a `data`
//! buffer empty at dispatch resets only the event-type buffer); the id
//! buffer persists across dispatches, because `Last-Event-ID` does.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use futures_util::Stream;

use crate::error::GatewayError;
use crate::event::GatewayEvent;
use crate::event::classify;

/// One parsed SSE frame, before classification.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SseFrame {
    /// The frame's `event:` field, when it carried one.
    pub(crate) event: Option<String>,
    /// The frame's `id:` field, when it carried one. The gateway puts
    /// the committed seq here.
    pub(crate) id: Option<String>,
    /// The frame's `data:` lines joined with `\n`.
    pub(crate) data: String,
}

/// Incremental SSE frame parser over a byte stream.
#[derive(Debug, Default)]
pub(crate) struct SseDecoder {
    /// Bytes received but not yet framed: a partial line, possibly
    /// ending mid-UTF-8-character or mid-CRLF.
    buffered: Vec<u8>,
    /// The current frame's `event` field.
    event: Option<String>,
    /// The last seen `id` field; persists across dispatches (Last-Event-ID).
    id: Option<String>,
    /// The current frame's `data` lines, each newline-terminated.
    data: String,
}

fn utf8_error(error: &std::string::FromUtf8Error) -> GatewayError {
    GatewayError::Wire(format!("event stream sent invalid UTF-8: {error}"))
}

impl SseDecoder {
    /// Feed one received chunk; returns every frame it completed.
    ///
    /// # Errors
    ///
    /// A completed line that is not valid UTF-8.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, GatewayError> {
        self.buffered.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(line) = self.next_line() {
            let line = String::from_utf8(line).map_err(|error| utf8_error(&error))?;
            if let Some(frame) = self.accept_line(&line) {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    /// Flush at end of stream: a trailing line fragment still counts as
    /// a line, and a fully buffered event is dispatched.
    ///
    /// # Errors
    ///
    /// A trailing fragment that is not valid UTF-8.
    pub(crate) fn finish(&mut self) -> Result<Vec<SseFrame>, GatewayError> {
        let mut frames = Vec::new();
        if !self.buffered.is_empty() {
            let line = String::from_utf8(std::mem::take(&mut self.buffered))
                .map_err(|error| utf8_error(&error))?;
            if let Some(frame) = self.accept_line(&line) {
                frames.push(frame);
            }
        }
        if let Some(frame) = self.dispatch() {
            frames.push(frame);
        }
        Ok(frames)
    }

    /// One complete line from the buffer, or `None` while the boundary
    /// is incomplete. A CR at the very end of the buffer waits: it may
    /// be the first half of a CRLF pair split by the chunk edge.
    fn next_line(&mut self) -> Option<Vec<u8>> {
        let end = self
            .buffered
            .iter()
            .position(|byte| *byte == b'\n' || *byte == b'\r')?;
        if self.buffered[end] == b'\r' && end + 1 == self.buffered.len() {
            return None;
        }
        let consumed = if self.buffered[end] == b'\r' && self.buffered[end + 1] == b'\n' {
            end + 2
        } else {
            end + 1
        };
        let line = self.buffered[..end].to_vec();
        self.buffered.drain(..consumed);
        Some(line)
    }

    /// Apply one complete line; a dispatched frame is returned.
    fn accept_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None; // a comment; never touches the buffers
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "id" => self.id = Some(value.to_owned()),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            _ => {} // `retry` and unknown fields are ignored
        }
        None
    }

    /// Dispatch the buffered frame, if any. An empty data buffer
    /// dispatches nothing and resets only the event-type buffer; the id
    /// buffer persists (Last-Event-ID does).
    fn dispatch(&mut self) -> Option<SseFrame> {
        if self.data.is_empty() {
            self.event = None;
            return None;
        }
        let data = std::mem::take(&mut self.data);
        Some(SseFrame {
            event: self.event.take(),
            id: self.id.clone(),
            data: data.trim_end_matches('\n').to_owned(),
        })
    }
}

/// The live session event stream of one session
/// ([`GatewayClient::subscribe`](crate::GatewayClient::subscribe)).
///
/// A poll-based [`Stream`], so it runs on any executor. It ends after
/// the gateway closes the connection; a transport failure surfaces as
/// one [`GatewayError`] item and then the end.
/// [`GatewayClient::resume`](crate::GatewayClient::resume)
/// re-subscribes from [`SessionEventStream::cursor`], the last
/// committed seq this stream delivered.
#[derive(Debug)]
pub struct SessionEventStream {
    /// The session this stream follows (for the reconnect helper).
    session: String,
    /// The HTTP response body, polled chunk by chunk.
    response: reqwest::Response,
    /// The SSE parser state.
    decoder: SseDecoder,
    /// Events parsed but not yet handed to the consumer.
    pending: VecDeque<GatewayEvent>,
    /// The last committed seq delivered, i.e. the resume cursor.
    last_seq: Option<u64>,
    /// The body ended; drain `pending`, then end.
    done: bool,
}

impl SessionEventStream {
    pub(crate) fn new(session: String, response: reqwest::Response) -> Self {
        Self {
            session,
            response,
            decoder: SseDecoder::default(),
            pending: VecDeque::new(),
            last_seq: None,
            done: false,
        }
    }

    /// The session this stream follows.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The last committed seq this stream delivered — the cursor a
    /// reconnect resumes from. `None` while nothing committed arrived.
    #[must_use]
    pub fn cursor(&self) -> Option<u64> {
        self.last_seq
    }

    /// Convert parsed frames to events and queue them, tracking the
    /// resume cursor as committed events pass by.
    fn enqueue(&mut self, frames: Vec<SseFrame>) {
        for frame in frames {
            let event = classify(frame);
            if let GatewayEvent::Committed(committed) = &event {
                self.last_seq = Some(committed.seq.0);
            }
            self.pending.push_back(event);
        }
    }
}

impl Stream for SessionEventStream {
    type Item = Result<GatewayEvent, GatewayError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.pending.pop_front() {
                return Poll::Ready(Some(Ok(event)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            let polled = {
                let mut chunk = std::pin::pin!(this.response.chunk());
                chunk.as_mut().poll(cx)
            };
            match polled {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(GatewayError::from(error))));
                }
                Poll::Ready(Ok(None)) => {
                    this.done = true;
                    match this.decoder.finish() {
                        Ok(frames) => this.enqueue(frames),
                        Err(error) => return Poll::Ready(Some(Err(error))),
                    }
                }
                Poll::Ready(Ok(Some(chunk))) => match this.decoder.push(chunk.as_ref()) {
                    Ok(frames) => this.enqueue(frames),
                    Err(error) => {
                        this.done = true;
                        return Poll::Ready(Some(Err(error)));
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(decoder: &mut SseDecoder, bytes: &str) -> Vec<SseFrame> {
        decoder.push(bytes.as_bytes()).expect("valid UTF-8")
    }

    /// A frame split across THREE chunks — mid-field, mid-data, and
    /// between the CR and LF of the terminator — parses to exactly the
    /// frame one whole write yields.
    #[test]
    fn a_frame_split_across_three_chunks_parses_like_one_whole_write() {
        let frame = "id: 7\ndata: {\"seq\":7}\n\n";
        let mut whole = SseDecoder::default();
        let whole = push(&mut whole, frame);

        let mut split = SseDecoder::default();
        let (a, rest) = frame.split_at(4); // mid-"data:"
        let (b, c) = rest.split_at(rest.len() / 2); // inside the JSON
        let mut got = Vec::new();
        for chunk in [a, b, c] {
            got.extend(push(&mut split, chunk));
        }
        got.extend(split.finish().expect("finish"));

        assert_eq!(got.len(), 1, "one frame comes out, got {got:?}");
        assert_eq!(got, whole, "chunking must not change the frame");
        assert_eq!(got[0].id.as_deref(), Some("7"), "the id is the cursor");
        assert_eq!(got[0].data, "{\"seq\":7}", "the data is joined intact");
    }

    /// Multi-line `data:` fields join with newlines.
    #[test]
    fn multi_line_data_joins_with_newlines() {
        let mut decoder = SseDecoder::default();
        let frames = push(&mut decoder, "data: first\ndata: second\n\n");
        assert_eq!(
            frames[0].data, "first\nsecond",
            "two data lines join with one newline"
        );
    }

    /// Comment lines (the keep-alive) are ignored and never reset a
    /// partially buffered event.
    #[test]
    fn comments_do_not_reset_a_partial_event() {
        let mut decoder = SseDecoder::default();
        let frames = push(&mut decoder, "data: one\n: keep-alive\ndata: two\n\n");
        assert_eq!(frames.len(), 1, "the comment is not a frame");
        assert_eq!(frames[0].data, "one\ntwo", "the comment was skipped");
    }

    /// CR, LF, and CRLF all terminate a line.
    #[test]
    fn cr_lf_and_crlf_all_terminate() {
        for terminator in ["\r\n", "\n", "\r"] {
            let mut decoder = SseDecoder::default();
            let mut frames = push(&mut decoder, &format!("data: x{terminator}{terminator}"));
            // A trailing bare CR is held to the end of stream, so the
            // flush completes the framing for that case.
            frames.extend(decoder.finish().expect("finish"));
            assert_eq!(
                frames[0].data, "x",
                "terminator {terminator:?} frames the event"
            );
        }
    }

    /// A CR that lands on the chunk edge waits for the next chunk: it
    /// may be half of a CRLF pair, and treating it as a bare terminator
    /// would emit a spurious empty line (and a spurious dispatch).
    #[test]
    fn a_trailing_cr_holds_until_the_next_chunk() {
        let mut decoder = SseDecoder::default();
        assert!(
            push(&mut decoder, "data: x\r").is_empty(),
            "a CR at the chunk edge frames nothing yet"
        );
        let frames = push(&mut decoder, "\ndata: y\n\n");
        assert_eq!(frames.len(), 1, "CRLF across the edge is one terminator");
        assert_eq!(frames[0].data, "x\ny", "both data lines survived");
    }

    /// A UTF-8 character split across chunks still parses.
    #[test]
    fn a_utf8_character_split_across_chunks_still_parses() {
        let mut decoder = SseDecoder::default();
        let line = "data: héllo\n\n";
        let boundary = "data: h".len();
        let (head, tail) = line.split_at(boundary);
        assert!(push(&mut decoder, head).is_empty(), "the é is incomplete");
        let frames = push(&mut decoder, tail);
        assert_eq!(frames[0].data, "héllo", "the split character reassembles");
    }

    /// End of stream flushes a fully buffered event with no trailing
    /// blank line.
    #[test]
    fn finish_flushes_a_pending_event() {
        let mut decoder = SseDecoder::default();
        assert!(
            push(&mut decoder, "data: tail").is_empty(),
            "no terminator yet"
        );
        let frames = decoder.finish().expect("finish");
        assert_eq!(frames.len(), 1, "EOF dispatches the buffered event");
        assert_eq!(frames[0].data, "tail");
    }

    /// An empty line with an empty data buffer dispatches nothing and
    /// does not clear the id buffer (Last-Event-ID persists).
    #[test]
    fn an_empty_dispatch_keeps_the_id() {
        let mut decoder = SseDecoder::default();
        push(&mut decoder, "id: 3\n\n");
        let frames = push(&mut decoder, "data: x\n\n");
        assert_eq!(frames.len(), 1, "the empty dispatch emitted nothing");
        assert_eq!(frames[0].id.as_deref(), Some("3"), "the id persists");
    }

    /// Unknown field names are ignored, per the SSE algorithm.
    #[test]
    fn unknown_fields_are_ignored() {
        let mut decoder = SseDecoder::default();
        let frames = push(&mut decoder, "retry: 1000\nx-note: hi\ndata: x\n\n");
        assert_eq!(frames.len(), 1, "only the data framed");
        assert_eq!(frames[0].data, "x");
    }

    /// The colon-value separator strips exactly one leading space.
    #[test]
    fn one_leading_space_is_stripped_from_values() {
        let mut decoder = SseDecoder::default();
        let frames = push(&mut decoder, "data:  kept\n\n");
        assert_eq!(frames[0].data, " kept", "only one space is stripped");
    }
}
