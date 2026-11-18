//! `builtin/view` — a windowed file view with line numbers (ACI: bounded).

use std::path::PathBuf;

use prax_contract::tool::{Scheduling, ToolDefinition, ToolImpl, ToolOutcome};

use crate::files::FileError;
use crate::{invalid, ok};

/// Maximum lines returned per call.
pub(crate) const VIEW_MAX_LINES: usize = 100;
/// Maximum file size view will touch (bytes) — the schema says
/// "bounded"; it must actually be.
pub(crate) const VIEW_LIMIT_BYTES: u64 = 512 * 1024;

/// The `builtin/view` tool. Ungated by design: a read has **no external
/// effect** — it mutates nothing, spawns nothing, and returns only
/// workspace bytes the operator already exposes — so there is nothing
/// for a policy verdict or an approval to protect. The serve policy
/// still catalogues `builtin/view` as Allow, keeping the posture
/// explicit.
#[derive(Debug)]
pub struct ViewTool {
    root: PathBuf,
}

impl ViewTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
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
        let resolved = match crate::files::WorkspaceRoot::new(self.root.clone()).resolve(path) {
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
        let size = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata.len(),
            Err(error) => return invalid(&format!("{}: {error}", resolved.display())),
        };
        if size > VIEW_LIMIT_BYTES {
            return invalid(&format!(
                "file is {size} bytes; the view limit is {VIEW_LIMIT_BYTES} — use read with a window instead"
            ));
        }
        let text = match std::fs::read_to_string(&resolved) {
            Ok(text) => text,
            Err(error) => return invalid(&format!("{}: {error}", resolved.display())),
        };
        let total = text.lines().count();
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
        let lines: Vec<String> = text
            .lines()
            .enumerate()
            .skip(start - 1)
            .take(window_end - start + 1)
            .map(|(index, line)| format!("{:>4} | {line}", index + 1))
            .collect();
        if lines.is_empty() {
            return invalid(&format!(
                "{path}: no lines in [{start}..{end}] (file has {total})"
            ));
        }
        let body = lines.join("\n");
        let truncated_note = if window_end < total {
            format!("\n(showing lines {start}–{window_end} of {total}; request a wider window)")
        } else {
            String::new()
        };
        ok(format!("{path}:{body}{truncated_note}"))
    }
}
