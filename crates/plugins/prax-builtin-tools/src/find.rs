//! `builtin/find` — find files by glob (ACI: bounded, `X of Y` counts).

use glob::Pattern;
use ignore::WalkBuilder;

use prax_contract::tool::{
    CancellationToken, Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome,
};

use crate::files::WorkspaceRoot;
use crate::{invalid, ok};

/// Maximum paths returned per call.
pub(crate) const FIND_MAX_RESULTS: usize = 50;

/// The `builtin/find` tool. Ungated: like `view`, it only reads names the
/// workspace already exposes — no external effect to protect.
#[derive(Debug)]
pub struct FindTool {
    root: WorkspaceRoot,
}

impl FindTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }
}

impl ToolImpl for FindTool {
    fn definition(&self) -> ToolDefinition {
        crate::find_definition().with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        self.find(&arguments, None)
    }

    /// The executor's path: the walk polls the batch token, so a cancel
    /// stops a long search instead of letting it run to completion.
    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.find(arguments, Some(&ctx.cancellation)))
    }
}

impl FindTool {
    /// Run the walk, stopping at the first entry after `cancellation`
    /// (when there is one) flips.
    fn find(
        &self,
        arguments: &serde_json::Value,
        cancellation: Option<&CancellationToken>,
    ) -> ToolOutcome {
        let cut = || cancellation.is_some_and(CancellationToken::is_cancelled);
        if cut() {
            return crate::cancelled("find");
        }
        let Some(pattern) = arguments.get("pattern").and_then(|v| v.as_str()) else {
            return invalid("find requires a `pattern` glob string");
        };
        let Ok(glob) = Pattern::new(pattern) else {
            return invalid(&format!(
                "`pattern` is not a valid glob: {pattern}; \
                 examples: `**/*.rs`, `src/*.ts`"
            ));
        };
        let root = self.root.as_path().to_path_buf();
        let mut matched: Vec<String> = Vec::new();
        let mut total = 0_usize;
        for entry in walk(&root) {
            if cut() {
                return crate::cancelled("find");
            }
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let Some(relative) = entry.path().strip_prefix(&root).ok() else {
                continue;
            };
            let relative = relative.to_string_lossy();
            if !glob.matches(&relative) {
                continue;
            }
            total += 1;
            if matched.len() < FIND_MAX_RESULTS {
                matched.push(relative.into_owned());
            }
        }
        if matched.is_empty() {
            return invalid(&format!(
                "no file matches `{pattern}`; widen the glob or check the path"
            ));
        }
        matched.sort();
        let truncated = total > matched.len();
        let note = if truncated {
            format!(
                "\n(showing first {} of {total} matches; narrow the pattern)",
                matched.len()
            )
        } else {
            String::new()
        };
        ok(format!(
            "{}\n{} file(s){note}",
            matched.join("\n"),
            matched.len()
        ))
    }
}

/// The shared gitignore-aware walk over the workspace. `require_git` is
/// off on purpose: a workspace without a `.git` directory still honors
/// its own `.gitignore`.
pub(crate) fn walk(root: &std::path::Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .build()
}
