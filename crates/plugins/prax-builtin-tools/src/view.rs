//! `builtin/view` — a windowed file view with line numbers (ACI: bounded).

use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use prax_contract::tool::{Scheduling, ToolDefinition, ToolImpl, ToolOutcome};

use crate::files::{FileError, WorkspaceRoot};
use crate::{invalid, ok};

/// Maximum lines returned per call.
pub(crate) const VIEW_MAX_LINES: usize = 100;
/// Total bytes one call may walk while locating the window and (when
/// the scan fits) the file's exact line count. Bounds one call's I/O
/// and memory no matter the file size — and, unlike a hard size
/// refusal, files past the cap still window fine, they just report
/// "at least" counts and hand the model the next `start` to continue.
pub(crate) const VIEW_SCAN_BYTE_CAP: u64 = 8 * 1024 * 1024;

/// The `builtin/view` tool. Ungated by design: a read has **no external
/// effect** — it mutates nothing, spawns nothing, and returns only
/// workspace bytes the operator already exposes — so there is nothing
/// for a policy verdict or an approval to protect. The serve policy
/// still catalogues `builtin/view` as Allow, keeping the posture
/// explicit.
#[derive(Debug)]
pub struct ViewTool {
    root: WorkspaceRoot,
}

impl ViewTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: WorkspaceRoot::new(root),
        }
    }
}

impl ToolImpl for ViewTool {
    fn definition(&self) -> ToolDefinition {
        crate::view_definition().with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(path) = arguments.get("path").and_then(|v| v.as_str()) else {
            return invalid("view requires a `path` string");
        };
        let resolved = match self.root.resolve(path) {
            Ok(resolved) => resolved,
            Err(FileError::Escape) => {
                return invalid(&format!("{path}: escapes the workspace root"));
            }
        };
        // ATTACKS (hunt): (a) view had NO size bound while read had
        // one — a huge file drowned the model through the "bounded"
        // tool; (b) symlinked targets exposed host files.
        if resolved.is_symlink() {
            return invalid(&format!("{path}: escapes the workspace root"));
        }
        // The window arithmetic is decided BEFORE any scanning, exactly
        // as before — only the read below changed shape.
        let start: usize = arguments
            .get("start")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1)
            .max(1);
        let default_end = start.saturating_add(VIEW_MAX_LINES).saturating_sub(1);
        let end: usize = arguments
            .get("end")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(default_end);
        // ATTACK (hunt, critical-adjacent): `end < start` underflowed
        // `window_end - start + 1` — panic in debug, a ~usize::MAX
        // take() (bound bypass) in release.
        let window_end = end
            .min(start.saturating_add(VIEW_MAX_LINES).saturating_sub(1))
            .max(start);

        // Stream the file line by line: only the window is retained,
        // and the whole scan is capped. A file over any fixed size
        // limit is therefore viewable in windows instead of being a
        // dead end that no shipped tool can open.
        let file = match std::fs::File::open(&resolved) {
            Ok(file) => file,
            Err(error) => return invalid(&format!("{}: {error}", resolved.display())),
        };
        let mut reader = BufReader::new(file);
        let mut retained: Vec<String> = Vec::new();
        let mut seen_lines = 0usize;
        let mut scanned = 0u64;
        let mut hit_cap = false;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => {
                    scanned = scanned.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                    if scanned > VIEW_SCAN_BYTE_CAP {
                        hit_cap = true;
                        break;
                    }
                    seen_lines += 1;
                    if line.ends_with('\n') {
                        line.pop();
                    }
                    if line.ends_with('\r') {
                        line.pop();
                    }
                    if (start..=window_end).contains(&seen_lines) {
                        retained.push(format!("{seen_lines:>4} | {line}"));
                    }
                }
                Err(error) => return invalid(&format!("{}: {error}", resolved.display())),
            }
        }
        if retained.is_empty() {
            if hit_cap {
                return invalid(&format!(
                    "{path}: stopped after scanning {VIEW_SCAN_BYTE_CAP} bytes without \
                     reaching line {start}; the file is too large to window that deep — \
                     view an earlier window"
                ));
            }
            return invalid(&format!(
                "{path}: no lines in [{start}..{end}] (file has {seen_lines})"
            ));
        }
        let body = retained.join("\n");
        let shown_end = start.saturating_add(retained.len()).saturating_sub(1);
        let truncated_note = if hit_cap {
            format!(
                "\n(showing lines {start}–{shown_end} of at least {seen_lines}; \
                 more lines follow — continue with \"start\": {})",
                shown_end.saturating_add(1)
            )
        } else if window_end < seen_lines {
            format!(
                "\n(showing lines {start}–{window_end} of {seen_lines}; request a wider window)"
            )
        } else {
            String::new()
        };
        ok(format!("{path}:{body}{truncated_note}"))
    }
}
