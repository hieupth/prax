//! Secret redaction for tool outputs — a PATTERN-BASED heuristic, stated
//! honestly: there is no secret store, no detection of what a secret IS.
//! The filter masks values it has SEEN under secret-shaped names:
//!
//! 1. **operator environment** — every variable whose NAME contains
//!    `token`, `key`, `secret`, `password`, or `credential`
//!    (case-insensitive) had its value captured when the plugin applied;
//! 2. **session-tracked exports** — every `export NAME=value` literal a
//!    model ran through `builtin/run` under a secret-shaped name is
//!    captured for THAT session.
//!
//! Any captured value appearing VERBATIM in built output text is replaced
//! with `[redacted]`. What this heuristic does NOT catch (by design, and
//! documented where the tools show it): values introduced indirectly
//! (`export T=$(cat file)`, a secret read from a file into a differently
//! named variable), names outside the pattern, and values shorter than
//! four characters (a tiny value would over-redact ordinary text).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Mutex;

use prax_contract::session::SessionId;

/// The substitution marker.
pub(crate) const REDACTED: &str = "[redacted]";

/// Values shorter than this are never captured: a one-character value
/// appearing in ordinary words would redact half the transcript.
const MIN_SECRET_LEN: usize = 4;

/// Whether a variable NAME is secret-shaped (the pattern above).
#[must_use]
pub(crate) fn is_secret_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    ["token", "key", "secret", "password", "credential"]
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// One `export NAME=value` literal parsed out of a command line: the
/// value runs from the first `=` to the next whitespace or shell
/// separator, with one layer of matching quotes stripped. A heuristic —
/// anything the shell computes (`export T=$(...)`) yields a literal that
/// will simply never match, which is the safe direction.
pub(crate) fn export_literal(command: &str) -> Option<(String, String)> {
    let rest = command.trim_start();
    let rest = rest.strip_prefix("export ").unwrap_or(rest);
    // One assignment per word; only the FIRST is inspected (a multi
    // export line is rare through this tool and the common form wins).
    let (name, value) = rest.split_once('=')?;
    let name = name.trim();
    if name.is_empty() || !name.chars().all(is_name_char) {
        return None;
    }
    // A quoted value runs to its MATCHING closing quote — the shell keeps
    // the spaces inside, so the literal must too (cutting at the first
    // space once kept `KEY="quoted value"` parsing as `"quoted`).
    let value: &str = if let Some(inner) = value.strip_prefix('"') {
        inner.split_once('"')?.0
    } else if let Some(inner) = value.strip_prefix('\'') {
        inner.split_once('\'')?.0
    } else {
        let end = value
            .find(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '>' | '<'))
            .unwrap_or(value.len());
        &value[..end]
    };
    Some((name.to_owned(), value.to_owned()))
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The redactor: captured secret values, global (operator environment)
/// and per-session (tracked exports), masked from built output text.
/// Cloned handles share the captured state (one per plugin).
#[derive(Debug, Default)]
pub struct Redactor {
    /// Values from the operator environment at capture time.
    operator: Vec<String>,
    /// Values exported by model commands, keyed by their session.
    sessions: Mutex<HashMap<SessionId, Vec<String>>>,
}

impl Redactor {
    /// Capture the operator environment's secret-shaped values once.
    #[must_use]
    pub fn from_operator_env() -> Self {
        let mut operator: Vec<String> = std::env::vars()
            .filter(|(name, value)| is_secret_name(name) && value.len() >= MIN_SECRET_LEN)
            .map(|(_, value)| value)
            .collect();
        operator.sort_unstable();
        operator.dedup();
        Self {
            operator,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// A redactor holding exactly these operator-level values (tests,
    /// presets; the operator-env capture stays the production path).
    #[must_use]
    pub fn with_secrets(values: &[&str]) -> Self {
        Self {
            operator: values
                .iter()
                .filter(|value| value.len() >= MIN_SECRET_LEN)
                .map(|value| (*value).to_owned())
                .collect(),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// An empty redactor: nothing captured, nothing masked (the default
    /// for a tool assembled without one; tests share one handle across
    /// calls to prove a captured export masks a later output).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Record a run command's secret-shaped export literals for
    /// `session`.
    ///
    /// # Panics
    ///
    /// Panics if the captured-values lock is poisoned.
    pub fn capture_command(&self, session: &SessionId, command: &str) {
        let Some((name, value)) = export_literal(command) else {
            return;
        };
        if !is_secret_name(&name) || value.len() < MIN_SECRET_LEN {
            return;
        }
        let mut sessions = self.sessions.lock().expect("redactor sessions lock");
        let captured = sessions.entry(session.clone()).or_default();
        if !captured.contains(&value) {
            captured.push(value);
        }
    }

    /// The values that may appear in this session's outputs.
    ///
    /// # Panics
    ///
    /// Panics if the captured-values lock is poisoned.
    fn values_for(&self, session: Option<&SessionId>) -> Vec<String> {
        let mut values = self.operator.clone();
        if let Some(session) = session
            && let Ok(sessions) = self.sessions.lock()
            && let Some(captured) = sessions.get(session)
        {
            values.extend(captured.iter().cloned());
        }
        // Longest first: a value that extends another masks its full
        // span, never leaving the tail of the longer one behind.
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        values
    }

    /// Replace every captured value's verbatim occurrences in `text`
    /// with [`REDACTED`].
    ///
    /// # Panics
    ///
    /// Panics if the captured-values lock is poisoned.
    pub fn redact<'a>(&self, session: Option<&SessionId>, text: &'a str) -> Cow<'a, str> {
        let values = self.values_for(session);
        if values.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut out = Cow::Borrowed(text);
        for value in values {
            if out.contains(value.as_str()) {
                out = Cow::Owned(out.replace(value.as_str(), REDACTED));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_session() -> SessionId {
        SessionId(uuid::Uuid::new_v4())
    }

    #[test]
    fn secret_names_match_the_pattern_case_insensitively() {
        for name in [
            "FOO_TOKEN",
            "api_key",
            "MySecret",
            "PASSWORD_HASH",
            "AWS_CREDENTIAL",
            "OPENAI_API_KEY",
        ] {
            assert!(is_secret_name(name), "{name} must match");
        }
        for name in ["PATH", "HOME", "EDITOR"] {
            assert!(!is_secret_name(name), "{name} must not match");
        }
        // A known false positive of the substring pattern — documented,
        // accepted: it only means a value that never appears verbatim is
        // carried around.
        assert!(
            is_secret_name("TOKENIZE_STOPWORDS_FILE"),
            "the substring pattern matches TOKEN inside a longer name"
        );
    }

    #[test]
    fn export_literal_parses_name_and_value() {
        assert_eq!(
            export_literal("export FOO_TOKEN=abc123"),
            Some(("FOO_TOKEN".to_owned(), "abc123".to_owned()))
        );
        assert_eq!(
            export_literal("export KEY=\"quoted value\" && echo hi"),
            Some(("KEY".to_owned(), "quoted value".to_owned()))
        );
        assert_eq!(export_literal("echo not an export"), None);
        assert_eq!(export_literal("export bare"), None);
    }

    #[test]
    fn captured_exports_mask_verbatim_occurrences_in_their_own_session() {
        let redactor = Redactor::empty();
        let session = fresh_session();
        redactor.capture_command(&session, "export FOO_TOKEN=abc123");
        assert_eq!(
            redactor.redact(Some(&session), "value is abc123 here"),
            "value is [redacted] here"
        );
        // Another session never captured it: untouched.
        let other = fresh_session();
        assert_eq!(
            redactor.redact(Some(&other), "value is abc123 here"),
            "value is abc123 here"
        );
    }

    #[test]
    fn operator_values_mask_everywhere_but_short_ones_never_capture() {
        let redactor = Redactor::with_secrets(&["super-secret-value", "ab"]);
        let session = fresh_session();
        assert_eq!(
            redactor.redact(Some(&session), "got super-secret-value back"),
            "got [redacted] back"
        );
        assert_eq!(
            redactor.redact(Some(&session), "ab stays visible"),
            "ab stays visible",
            "a sub-minimum value must never capture"
        );
    }

    #[test]
    fn the_longer_of_two_overlapping_values_masks_first() {
        let redactor = Redactor::with_secrets(&["abc123"]);
        let session = fresh_session();
        redactor.capture_command(&session, "export FOO_TOKEN=abc123-longer");
        assert_eq!(
            redactor.redact(Some(&session), "abc123-longer and abc123"),
            "[redacted] and [redacted]"
        );
    }
}
