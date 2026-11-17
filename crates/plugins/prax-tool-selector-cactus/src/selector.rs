//! The selector seam, the heuristic fallback, and the degrade contract.

use prax_contract::tool::ToolSnapshot;

/// One selection result: the tools to advertise plus whether this is the
/// full set or a (possibly engine-chosen) subset.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    /// The schemas to advertise this step.
    pub schemas: Vec<prax_contract::llm::ToolSchema>,
    /// `true` when this is the unfiltered full set (the engine was
    /// absent or degraded) — surfaced to the operator, never silent.
    pub degraded_to_full: bool,
    /// Human-readable note ("" when clean; the warning when degraded).
    pub note: String,
}

/// The selector engine seam. `crate::NeedleSelector` (feature
/// `needle`) wraps the pure-Rust needle-rs runtime; `cactus-sys`
/// remains the FFI target, and the heuristic covers the no-engine case.
pub trait SelectorEngine: Send + Sync {
    /// Select tools for this step.
    ///
    /// # Errors
    ///
    /// "I cannot select" — the caller degrades to the full set with a
    /// visible warning.
    fn select(
        &self,
        query: &str,
        snapshot: &ToolSnapshot,
    ) -> Result<Vec<prax_contract::llm::ToolSchema>, String>;
}

/// The always-fine degradation: full toolset, visible warning.
#[must_use]
pub fn full_set(snapshot: &ToolSnapshot, reason: &str) -> Selection {
    Selection {
        schemas: snapshot.schemas.clone(),
        degraded_to_full: true,
        note: format!("tool-selector degraded: {reason}"),
    }
}

/// A deterministic relevance scorer: query keywords vs tool names +
/// descriptions. No external dependency; honest about being a
/// heuristic.
pub struct HeuristicSelector {
    /// Never advertise fewer than this many tools (the query might need
    /// something the scoring missed).
    pub floor: usize,
}

impl std::fmt::Debug for HeuristicSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeuristicSelector")
            .field("floor", &self.floor)
            .finish()
    }
}

impl HeuristicSelector {
    /// A selector keeping at least 3 tools, at most half the set.
    #[must_use]
    pub fn new() -> Self {
        Self { floor: 3 }
    }
}

impl Default for HeuristicSelector {
    fn default() -> Self {
        Self::new()
    }
}

impl SelectorEngine for HeuristicSelector {
    fn select(
        &self,
        query: &str,
        snapshot: &ToolSnapshot,
    ) -> Result<Vec<prax_contract::llm::ToolSchema>, String> {
        let lowered: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .filter(|word| word.len() > 2)
            .map(str::to_owned)
            .collect();
        let query_words: Vec<&str> = lowered.iter().map(String::as_str).collect();
        let mut scored: Vec<(usize, &prax_contract::llm::ToolSchema)> = snapshot
            .schemas
            .iter()
            .map(|schema| {
                let hay = format!("{} {}", schema.name, schema.description).to_lowercase();
                let score = query_words
                    .iter()
                    .filter(|word| hay.contains(*word))
                    .count();
                (score, schema)
            })
            .collect();
        scored.sort_by_key(|&(score, _)| std::cmp::Reverse(score));
        let len = snapshot.schemas.len();
        // Fraction → count without casts: count * numerator / denominator
        let ceiling = len.div_ceil(2);
        let max = ceiling.max(self.floor).min(len);
        Ok(scored
            .into_iter()
            .take(max)
            .map(|(_, schema)| schema.clone())
            .collect())
    }
}

/// The `prax/tool-selector` service: wraps an engine (or `None`) and
/// enforces the degrade contract.
pub struct ToolSelectorService {
    engine: Option<std::sync::Arc<dyn SelectorEngine>>,
}

impl std::fmt::Debug for ToolSelectorService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolSelectorService")
            .field("has_engine", &self.engine.is_some())
            .finish()
    }
}

impl ToolSelectorService {
    /// A selector over an engine (or no engine — always degrades).
    #[must_use]
    pub fn new(engine: Option<std::sync::Arc<dyn SelectorEngine>>) -> Self {
        Self { engine }
    }

    /// Select the advertised toolset for one step. The degrade contract:
    /// engine absent or failing ⇒ full set + visible warning.
    #[must_use]
    pub fn select(&self, query: &str, snapshot: &ToolSnapshot) -> Selection {
        let Some(engine) = &self.engine else {
            return full_set(snapshot, "no selector engine mounted");
        };
        match engine.select(query, snapshot) {
            Ok(schemas) if schemas.is_empty() => full_set(snapshot, "selector returned nothing"),
            Ok(schemas) => Selection {
                schemas,
                degraded_to_full: false,
                note: String::new(),
            },
            Err(reason) => full_set(snapshot, &reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::llm::ToolSchema;
    use prax_contract::tool::NamespacedName;

    fn snapshot(names: &[(&str, &str)]) -> ToolSnapshot {
        ToolSnapshot {
            generation: prax_contract::tool::Generation(1),
            version: 1,
            schemas: names
                .iter()
                .map(|(name, description)| ToolSchema {
                    name: NamespacedName {
                        namespace: "t".to_owned(),
                        name: (*name).to_owned(),
                    },
                    description: (*description).to_owned(),
                    parameters: serde_json::json!({}),
                })
                .collect(),
        }
    }

    struct FailingEngine;

    impl SelectorEngine for FailingEngine {
        fn select(
            &self,
            _query: &str,
            _snapshot: &ToolSnapshot,
        ) -> Result<Vec<ToolSchema>, String> {
            Err("engine exploded".to_owned())
        }
    }

    #[test]
    fn no_engine_degrades_to_full_with_warning() {
        let selector = ToolSelectorService::new(None);
        let snap = snapshot(&[("bash", "shell"), ("read", "file"), ("edit", "file")]);
        let selection = selector.select("run ls", &snap);
        assert!(selection.degraded_to_full);
        assert_eq!(selection.schemas.len(), 3, "full set, nothing hidden");
        assert!(selection.note.contains("no selector engine"));
    }

    #[test]
    fn failing_engine_degrades_visibly() {
        let selector = ToolSelectorService::new(Some(std::sync::Arc::new(FailingEngine)));
        let snap = snapshot(&[("bash", "shell"), ("read", "file")]);
        let selection = selector.select("anything", &snap);
        assert!(selection.degraded_to_full);
        assert!(
            selection.note.contains("engine exploded"),
            "reason surfaces"
        );
    }

    #[test]
    fn heuristic_scores_relevant_tools_higher() {
        let snap = snapshot(&[
            ("bash", "run shell commands"),
            ("read", "read a file"),
            ("edit", "edit a file"),
            ("search", "search the web"),
        ]);
        let heuristic = HeuristicSelector::new();
        let selected = heuristic.select("read the file", &snap).expect("scores");
        let names: Vec<String> = selected
            .iter()
            .map(|schema| schema.name.name.clone())
            .collect();
        assert!(
            names.contains(&"read".to_owned()),
            "the relevant tool ranks: {names:?}"
        );
    }

    #[test]
    fn heuristic_never_returns_empty() {
        let snap = snapshot(&[("a", "x"), ("b", "y"), ("c", "z")]);
        let heuristic = HeuristicSelector::new();
        let selected = heuristic
            .select("completely unrelated", &snap)
            .expect("scores");
        assert!(!selected.is_empty(), "the floor guarantees a non-empty set");
    }
}
