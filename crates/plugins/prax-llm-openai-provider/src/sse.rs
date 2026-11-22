//! A minimal server-sent-events line parser.
//!
//! SSE is line-oriented: events are `data: <payload>` lines terminated by
//! a blank line. For chat-completions streams each event carries one JSON
//! chunk, and the sentinel `data: [DONE]` ends the stream. This parser
//! knows exactly that much and nothing more.

/// Incremental SSE parser: feed raw bytes, receive `data` payloads.
#[derive(Debug, Default)]
pub struct SseParser {
    /// Raw bytes not yet part of a completed line. Lines are decoded as
    /// UTF-8 only once complete: a multibyte character split across
    /// transport chunks stays intact instead of becoming U+FFFD.
    buffer: Vec<u8>,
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
    ///
    /// Decoding happens per COMPLETED line, never per chunk: `reqwest`
    /// chunks are arbitrary byte slices, and a multibyte UTF-8 character
    /// split across a chunk boundary decoded per chunk would be committed
    /// to model history as U+FFFD replacement characters.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.buffer.drain(..=newline).collect();
            // Strip the terminating \n (and a preceding \r); what remains
            // is a complete line, so any invalid bytes here are genuinely
            // invalid UTF-8 from the provider, not a chunk-boundary tear.
            let end = line_bytes.len() - 1;
            let end = if end > 0 && line_bytes[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            let line = String::from_utf8_lossy(&line_bytes[..end]);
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

    #[test]
    fn multibyte_characters_survive_per_byte_chunking() {
        // Worst-case transport chunking: every byte arrives on its own.
        // Per-chunk lossy decoding used to turn each split multibyte
        // character into U+FFFD; decoding complete lines keeps the text
        // intact.
        let payload = "{\"t\":\"Tiếng Việt 🎉 end\"}";
        let frame = format!("data: {payload}\n\n");
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for byte in frame.as_bytes() {
            events.extend(parser.feed(std::slice::from_ref(byte)));
        }
        assert_eq!(
            events,
            vec![SseEvent::Data(payload.to_owned())],
            "multibyte text split across chunks must decode intact"
        );
        assert!(payload.contains('ế') && payload.contains('🎉'));
    }

    #[test]
    fn multibyte_characters_survive_split_frames() {
        // One chunk boundary lands inside "ế" (3 bytes), another inside
        // the 🎉 emoji (4 bytes).
        let payload = "{\"t\":\"Tiếng Việt 🎉 end\"}";
        let bytes = format!("data: {payload}\n\n").into_bytes();
        let (a, rest) = bytes.split_at(15);
        let (b, c) = rest.split_at(13);
        let mut parser = SseParser::new();
        let mut events = parser.feed(a);
        events.extend(parser.feed(b));
        events.extend(parser.feed(c));
        assert_eq!(events, vec![SseEvent::Data(payload.to_owned())]);
    }
}
