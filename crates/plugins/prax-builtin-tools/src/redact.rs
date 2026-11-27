//! Secret redaction for tool outputs — a PATTERN-BASED heuristic, stated
//! honestly: there is no secret store, no detection of what a secret IS.
//! The filter masks values it has SEEN under secret-shaped names:
//!
//! 1. **operator environment** — every variable whose NAME contains a
//!    credential marker — `token`, `key`, `secret`, `password`,
//!    `credential`, `pass`, `passwd`, `auth`, `cert`, `private`,
//!    `pwd`, `cookie`, `bearer`, or `signature` — where the marker is
//!    NOT followed by another ASCII letter (case-insensitive) had its
//!    value captured when the plugin applied. The boundary rule keeps
//!    compounds alive: `GIT_AUTHOR_NAME` survives (`auth` is followed
//!    by `o`) while `MY_AUTH`, `SSH_PRIVATE_KEY`, and
//!    `PRAX_DEPLOY_PASS` are caught;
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

/// The credential markers a variable NAME is matched against
/// (case-insensitive substrings). `passwd` needs its own entry: `pass`
/// is bounded by the following-letter rule inside it.
const MARKERS: [&str; 14] = [
    "token",
    "key",
    "secret",
    "password",
    "credential",
    "pass",
    "passwd",
    "auth",
    "cert",
    "private",
    "pwd",
    "cookie",
    "bearer",
    "signature",
];

/// Whether a variable NAME is secret-shaped: it contains one of the
/// [`MARKERS`] at a position where the marker is NOT followed by
/// another ASCII letter (a digit still counts — `TOKEN2` is
/// secret-shaped). The boundary keeps compounds alive
/// (`GIT_AUTHOR_NAME` survives, `MY_AUTH` is caught) and rejects
/// lookalikes (`PASSPORT_NO`, `CERTAINTY`, `PRAX_DEPLOY_PATH`). A
/// false negative leaks, so the rule errs wide; a false positive only
/// carries a value around that never appears.
#[must_use]
pub(crate) fn is_secret_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    MARKERS
        .iter()
        .any(|marker| contains_marker(&lowered, marker))
}

/// Whether `lowered` holds `marker` at a position whose following
/// character is not another ASCII letter.
fn contains_marker(lowered: &str, marker: &str) -> bool {
    let mut haystack = lowered;
    while let Some(start) = haystack.find(marker) {
        let after = &haystack[start + marker.len()..];
        match after.chars().next() {
            // End of name, or a non-letter (`_`, a digit): a marker
            // occurrence.
            None => return true,
            Some(next) if !next.is_ascii_alphabetic() => return true,
            // Swallowed by a compound (`AUTHOR` over `auth`): keep
            // searching after this occurrence.
            _ => {}
        }
        haystack = after;
    }
    false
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
        // The following-letter boundary rule turned this old substring
        // false positive into a clean negative: the `token` inside
        // TOKENIZE is followed by `e`, so the name matches nothing.
        assert!(
            !is_secret_name("TOKENIZE_STOPWORDS_FILE"),
            "a marker swallowed by a compound no longer matches"
        );
    }

    /// RED (f2a-redact, LOW — live-probed): `PRAX_DEPLOY_PASS` leaked
    /// verbatim — the marker list knew `password` but not `pass`, and
    /// the other common credential spellings (`auth`, `cert`,
    /// `private`, `pwd`, `cookie`, `bearer`, `signature`) were blind
    /// too. A marker matches only where it is NOT followed by another
    /// ASCII letter, so compounds survive: `GIT_AUTHOR_NAME` (`auth`
    /// followed by `o`) and `PRAX_DEPLOY_PATH` match nothing, while
    /// `MY_AUTH`, `CLIENT_CERT`, `SSH_PRIVATE_KEY`, and `DB_PASSWD` are
    /// caught.
    #[test]
    fn credential_markers_match_without_swallowing_compounds() {
        for name in [
            "PRAX_DEPLOY_PASS",
            "MY_AUTH",
            "CLIENT_CERT",
            "SSH_PRIVATE_KEY",
            "DB_PASSWD",
            "SESSION_COOKIE",
            "ROOT_PWD",
            "GIT_BEARER",
            "RELEASE_SIGNATURE",
        ] {
            assert!(is_secret_name(name), "{name} must match");
        }
        for name in [
            "PRAX_DEPLOY_PATH",
            "GIT_AUTHOR_NAME",
            "PASSPORT_NO",
            "CERTAINTY",
        ] {
            assert!(!is_secret_name(name), "{name} must not match");
        }
    }

    /// The widened markers work end to end: a secret-shaped export is
    /// captured and masked, a lookalike non-secret name is not
    /// captured at all.
    #[test]
    fn the_widened_markers_capture_exports_and_mask_outputs() {
        let redactor = Redactor::empty();
        let session = fresh_session();
        redactor.capture_command(&session, "export PRAX_DEPLOY_PASS=hunter2-secret");
        assert_eq!(
            redactor.redact(Some(&session), "pass is hunter2-secret ok"),
            "pass is [redacted] ok",
            "the live-probed leak masks now"
        );
        let plain = fresh_session();
        redactor.capture_command(&plain, "export PRAX_DEPLOY_PATH=/opt/deploy");
        assert_eq!(
            redactor.redact(Some(&plain), "deploying to /opt/deploy"),
            "deploying to /opt/deploy",
            "a lookalike non-secret name is never captured"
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
