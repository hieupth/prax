//! A minimal server-sent-events line parser.
//!
//! SSE is line-oriented: events are `data: <payload>` lines terminated by
//! a blank line. For chat-completions streams each event carries one JSON
//! chunk, and the sentinel `data: [DONE]` ends the stream. This parser
//! knows exactly that much and nothing more.

/// Incremental SSE parser: feed raw text bytes, receive `data` payloads.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: String,
}

/// One parsed SSE event payload (the text after `data: `).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SseEvent {
    /// A `data:` payload line.
    Data(String),
    /// The `[DONE]` sentinel — the provider's terminal frame.
    Done,
}

impl SseParser {
    /// A fresh parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes; returns the events completed by this feed, in
    /// order. Incomplete trailing lines stay buffered until the next feed.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buffer.push_str(&String::from_utf8_lossy(bytes));
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=newline).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(payload) = line.strip_prefix("data:") {
                // SSE strips exactly ONE optional space after the
                // field name; everything after it IS the payload. A
                // full `trim()` here used to EAT spaces that fell on a
                // chunk boundary, silently gluing streamed words
                // together ("Xin chào" + " bạn" arrived as
                // "Xin chàobạn") — the red-team battery caught it.
                let payload = payload.strip_prefix(' ').unwrap_or(payload);
                if payload == "[DONE]" {
                    events.push(SseEvent::Done);
                } else if !payload.is_empty() {
                    events.push(SseEvent::Data(payload.to_owned()));
                }
            }
            // Non-data lines (comments, event:, retry:) are ignored.
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_and_merged_frames() {
        let mut parser = SseParser::new();
        assert!(
            parser.feed(b"data: {\"a\"").is_empty(),
            "partial line buffers"
        );
        let events = parser.feed(b":1}\n\ndata: [DONE]\n\n");
        assert_eq!(
            events,
            vec![SseEvent::Data("{\"a\":1}".to_owned()), SseEvent::Done]
        );
    }

    #[test]
    fn ignores_comments_and_keepalives() {
        let mut parser = SseParser::new();
        let events = parser.feed(b": keepalive\n\n");
        assert_eq!(events.len(), 0, "keepalives produce no events");
    }
}
