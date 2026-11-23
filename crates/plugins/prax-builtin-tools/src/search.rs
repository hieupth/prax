//! `builtin/search` — content search (ACI: bounded, `X of Y` counts).

use glob::Pattern;
use regex::Regex;

use prax_contract::tool::{
    CancellationToken, Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome,
};

use crate::files::WorkspaceRoot;
use crate::find::walk;
use crate::{invalid, ok};

/// Maximum matches returned per call.
pub(crate) const SEARCH_MAX_MATCHES: usize = 30;
/// Files larger than this are skipped (a match inside a minified blob
/// would drown the model anyway).
pub(crate) const SEARCH_FILE_LIMIT_BYTES: u64 = 1024 * 1024;
/// Longest snippet shown per match.
const SEARCH_SNIPPET_CHARS: usize = 200;

/// The `builtin/search` tool. Ungated: reads workspace bytes only.
#[derive(Debug)]
pub struct SearchTool {
    root: WorkspaceRoot,
}

impl SearchTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }
}

impl ToolImpl for SearchTool {
    fn definition(&self) -> ToolDefinition {
        crate::search_definition().with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        self.search(&arguments, None)
    }

    /// The executor's path: the walk polls the batch token, so a cancel
    /// stops a long search instead of letting it run to completion.
    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.search(arguments, Some(&ctx.cancellation)))
    }
}

impl SearchTool {
    /// Run the search, stopping at the first file after `cancellation`
    /// (when there is one) flips.
    fn search(
        &self,
        arguments: &serde_json::Value,
        cancellation: Option<&CancellationToken>,
    ) -> ToolOutcome {
        let cut = || cancellation.is_some_and(CancellationToken::is_cancelled);
        if cut() {
            return crate::cancelled("search");
        }
        let Some(pattern) = arguments.get("pattern").and_then(|v| v.as_str()) else {
            return invalid("search requires a `pattern` regex string");
        };
        let Ok(regex) = Regex::new(pattern) else {
            return invalid(&format!(
                "`pattern` is not a valid regex: {pattern}; \
                 escape regex metacharacters to search them literally"
            ));
        };
        let file_glob = arguments.get("glob").and_then(|v| v.as_str());
        let file_glob = match file_glob {
            Some(spec) => match Pattern::new(spec) {
                Ok(glob) => Some(glob),
                Err(_) => {
                    return invalid(&format!("`glob` is not a valid glob: {spec}"));
                }
            },
            None => None,
        };
        let root = self.root.as_path().to_path_buf();
        let mut lines: Vec<String> = Vec::new();
        let mut total = 0_usize;
        for entry in walk(&root) {
            if cut() {
                return crate::cancelled("search");
            }
            let Ok(entry) = entry else { continue };
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let Some(relative) = entry.path().strip_prefix(&root).ok() else {
                continue;
            };
            let relative = relative.to_string_lossy();
            if let Some(glob) = &file_glob
                && !glob.matches(&relative)
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.len() > SEARCH_FILE_LIMIT_BYTES {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue; // binary or unreadable: not a match target
            };
            for (index, line) in text.lines().enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                total += 1;
                if lines.len() < SEARCH_MAX_MATCHES {
                    let snippet: String = if line.len() > SEARCH_SNIPPET_CHARS {
                        let cut: String = line.chars().take(SEARCH_SNIPPET_CHARS).collect();
                        format!("{cut}…")
                    } else {
                        line.to_owned()
                    };
                    let snippet = snippet.trim();
                    lines.push(format!("{relative}:{}: {snippet}", index + 1));
                }
            }
        }
        if lines.is_empty() {
            return invalid(&format!(
                "no line matches `{pattern}`; loosen the regex or drop the `glob` filter"
            ));
        }
        let truncated = total > lines.len();
        let note = if truncated {
            format!(
                "\n(showing first {} of {total} matches; narrow the pattern)",
                lines.len()
            )
        } else {
            String::new()
        };
        ok(format!(
            "{}\n{} match(es){note}",
            lines.join("\n"),
            lines.len()
        ))
    }
}
