//! The declarative DAG: parse, digest, validate whole-before-any-run.

use std::collections::{BTreeMap, BTreeSet};

/// One node: a child-agent task plus its dependencies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeSpec {
    /// Node id, unique within the workflow.
    pub id: String,
    /// The task handed to the child agent.
    pub task: String,
    /// Node ids this node waits on.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// A whole workflow spec (the model authors this JSON).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowSpec {
    /// Every node. Validated: unique ids, known dependencies, acyclic.
    pub nodes: Vec<NodeSpec>,
}

/// Why a spec was refused. Whole-DAG validation runs BEFORE any node —
/// a workflow with a broken graph never starts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SpecError {
    /// The JSON does not deserialize into a spec (wrong shape, missing
    /// or mistyped fields); the serde detail is preserved verbatim.
    #[error("invalid workflow spec: {0}")]
    Parse(String),
    /// No nodes at all.
    #[error("a workflow needs at least one node")]
    Empty,
    /// Two nodes share an id.
    #[error("duplicate node id `{0}`")]
    DuplicateId(String),
    /// A dependency names no node.
    #[error("node `{node}` depends on unknown `{dependency}`")]
    UnknownDependency {
        /// The node with the bad edge.
        node: String,
        /// The dependency that does not exist.
        dependency: String,
    },
    /// The graph has a cycle.
    #[error("the workflow graph has a cycle involving `{0}`")]
    Cycle(String),
}

impl WorkflowSpec {
    /// Parse from its JSON value (the model's authoring surface).
    ///
    /// # Errors
    ///
    /// Any [`SpecError`]; a JSON value that does not deserialize into a
    /// spec is [`SpecError::Parse`] carrying serde's own detail — the
    /// model sees WHY its authoring was refused, never a bare
    /// "empty workflow".
    pub fn from_value(value: &serde_json::Value) -> Result<Self, SpecError> {
        let spec: WorkflowSpec = serde_json::from_value(value.clone())
            .map_err(|error| SpecError::Parse(error.to_string()))?;
        spec.validate()?;
        Ok(spec)
    }

    /// Whole-DAG validation: unique ids, known dependencies, acyclic.
    ///
    /// # Errors
    ///
    /// [`SpecError`] naming the first violated rule.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.nodes.is_empty() {
            return Err(SpecError::Empty);
        }
        let mut ids = BTreeSet::new();
        for node in &self.nodes {
            if !ids.insert(&node.id) {
                return Err(SpecError::DuplicateId(node.id.clone()));
            }
        }
        for node in &self.nodes {
            for dependency in &node.depends_on {
                if !ids.contains(dependency) {
                    return Err(SpecError::UnknownDependency {
                        node: node.id.clone(),
                        dependency: dependency.clone(),
                    });
                }
            }
        }
        // Cycle check: Kahn's algorithm — repeatedly remove ready nodes.
        let mut pending: BTreeMap<&str, BTreeSet<&str>> = self
            .nodes
            .iter()
            .map(|node| {
                (
                    node.id.as_str(),
                    node.depends_on.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let total = pending.len();
        let mut removed = 0;
        loop {
            let ready: Vec<&str> = pending
                .iter()
                .filter(|(_, deps)| deps.is_empty())
                .map(|(id, _)| *id)
                .collect();
            if ready.is_empty() {
                break;
            }
            for id in &ready {
                pending.remove(id);
                for deps in pending.values_mut() {
                    deps.remove(id);
                }
            }
            removed += ready.len();
        }
        if removed < total {
            let stuck = pending.keys().next().copied().unwrap_or("?");
            return Err(SpecError::Cycle(stuck.to_owned()));
        }
        Ok(())
    }

    /// The stable digest binding this spec: same digest ⇔ same spec.
    #[must_use]
    pub fn digest(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut nodes = self.nodes.clone();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        for node in &nodes {
            node.id.hash(&mut hasher);
            node.task.hash(&mut hasher);
            let mut deps = node.depends_on.clone();
            deps.sort();
            deps.hash(&mut hasher);
        }
        format!("{:016x}", hasher.finish())
    }

    /// Nodes whose dependencies are all satisfied by `settled`.
    #[must_use]
    pub fn ready_nodes(&self, settled: &BTreeSet<String>) -> Vec<&NodeSpec> {
        self.nodes
            .iter()
            .filter(|node| !settled.contains(&node.id))
            .filter(|node| node.depends_on.iter().all(|dep| settled.contains(dep)))
            .collect()
    }

    /// A node by id.
    #[must_use]
    pub fn node(&self, id: &str) -> Option<&NodeSpec> {
        self.nodes.iter().find(|node| node.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_json(nodes: serde_json::Value) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("nodes".to_owned(), nodes);
        serde_json::Value::Object(object)
    }

    #[test]
    fn valid_dag_parses_and_validates() {
        let value = spec_json(serde_json::json!([
            { "id": "a", "task": "analyze" },
            { "id": "b", "task": "build", "depends_on": ["a"] },
            { "id": "c", "task": "summarize", "depends_on": ["a", "b"] },
        ]));
        let spec = WorkflowSpec::from_value(&value).expect("valid");
        assert_eq!(spec.nodes.len(), 3);
        assert_eq!(spec.digest(), spec.digest(), "digest is stable");
    }

    #[test]
    fn duplicate_ids_cycle_and_unknown_deps_are_refused_whole() {
        let duplicate = spec_json(serde_json::json!([
            { "id": "a", "task": "x" },
            { "id": "a", "task": "y" },
        ]));
        assert!(matches!(
            WorkflowSpec::from_value(&duplicate),
            Err(SpecError::DuplicateId(_))
        ));

        let cycle = spec_json(serde_json::json!([
            { "id": "a", "task": "x", "depends_on": ["b"] },
            { "id": "b", "task": "y", "depends_on": ["a"] },
        ]));
        assert!(matches!(
            WorkflowSpec::from_value(&cycle),
            Err(SpecError::Cycle(_))
        ));

        let unknown = spec_json(serde_json::json!([
            { "id": "a", "task": "x", "depends_on": ["ghost"] },
        ]));
        assert!(matches!(
            WorkflowSpec::from_value(&unknown),
            Err(SpecError::UnknownDependency { .. })
        ));
    }

    /// A malformed spec is a PARSE error carrying serde's own detail —
    /// the model must see why its authoring was refused, never the
    /// misleading "empty workflow" message.
    #[test]
    fn malformed_specs_carry_the_serde_detail_not_empty() {
        let wrong_shape = spec_json(serde_json::json!("not-an-array"));
        let error = WorkflowSpec::from_value(&wrong_shape).expect_err("refused");
        let SpecError::Parse(detail) = &error else {
            panic!("a malformed spec is a parse error, got {error:?}");
        };
        assert!(
            detail.contains("invalid type"),
            "serde's own detail survives: {detail}"
        );
        assert_ne!(
            error.to_string(),
            SpecError::Empty.to_string(),
            "a parse failure must never masquerade as an empty workflow"
        );

        let missing_field = spec_json(serde_json::json!([
            { "id": "a", "depends_on": [] },
        ]));
        let SpecError::Parse(detail) =
            WorkflowSpec::from_value(&missing_field).expect_err("refused")
        else {
            panic!("a node without `task` is a parse error");
        };
        assert!(
            detail.contains("task"),
            "the missing field is named: {detail}"
        );

        let not_an_object = serde_json::json!([1, 2, 3]);
        assert!(matches!(
            WorkflowSpec::from_value(&not_an_object),
            Err(SpecError::Parse(_))
        ));
    }

    /// A spec that PARSES but has no nodes is still the honest `Empty`.
    #[test]
    fn a_valid_shape_with_no_nodes_is_empty() {
        let empty = spec_json(serde_json::json!([]));
        assert!(matches!(
            WorkflowSpec::from_value(&empty),
            Err(SpecError::Empty)
        ));
    }

    #[test]
    fn ready_nodes_follow_the_dependencies() {
        let value = spec_json(serde_json::json!([
            { "id": "a", "task": "first" },
            { "id": "b", "task": "second", "depends_on": ["a"] },
            { "id": "c", "task": "third", "depends_on": ["a"] },
            { "id": "d", "task": "last", "depends_on": ["b", "c"] },
        ]));
        let spec = WorkflowSpec::from_value(&value).expect("valid");
        let empty = BTreeSet::new();
        let ready: Vec<&str> = spec
            .ready_nodes(&empty)
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, vec!["a"], "only the root is ready");
        let mut settled = BTreeSet::new();
        settled.insert("a".to_owned());
        let ready: Vec<&str> = spec
            .ready_nodes(&settled)
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, vec!["b", "c"], "both branches open");
        settled.insert("b".to_owned());
        settled.insert("c".to_owned());
        let ready: Vec<&str> = spec
            .ready_nodes(&settled)
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, vec!["d"], "the join unblocks");
    }

    #[test]
    fn different_specs_mean_different_digests() {
        let first = WorkflowSpec::from_value(&spec_json(serde_json::json!([
            { "id": "a", "task": "one" },
        ])))
        .expect("valid");
        let second = WorkflowSpec::from_value(&spec_json(serde_json::json!([
            { "id": "a", "task": "two" },
        ])))
        .expect("valid");
        assert_ne!(first.digest(), second.digest());
    }
}
