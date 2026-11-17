//! File tools: confinement, atomicity, ambiguity refusal.

use prax_contract::tool::ToolOutcome;
use prax_tools::files::{EditTool, ReadTool, WorkspaceRoot, WriteTool, register_all};
use prax_tools::registry::{ToolImpl, ToolRegistryService};

fn temp_root(tag: &str) -> WorkspaceRoot {
    let dir = std::env::temp_dir().join(format!("prax-files-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    WorkspaceRoot::new(dir)
}

fn read_of(root: &WorkspaceRoot) -> ReadTool {
    ReadTool::new(root.clone())
}

fn write_of(root: &WorkspaceRoot) -> WriteTool {
    WriteTool::new(root.clone())
}

fn edit_of(root: &WorkspaceRoot) -> EditTool {
    EditTool::new(root.clone())
}

#[test]
fn write_then_read_round_trips() {
    let root = temp_root("rw");
    write_of(&root).invoke(serde_json::json!({ "path": "a.txt", "content": "hello" }));
    let outcome = read_of(&root).invoke(serde_json::json!({ "path": "a.txt" }));
    let ToolOutcome::Succeeded { content, .. } = outcome else {
        panic!("read failed");
    };
    assert!(format!("{content:?}").contains("hello"));
}

#[test]
fn escaping_paths_are_refused() {
    let root = temp_root("escape");
    for evil in ["../outside.txt", "a/../../b.txt"] {
        let outcome = write_of(&root).invoke(serde_json::json!({ "path": evil, "content": "x" }));
        let ToolOutcome::Failed { error, .. } = outcome else {
            panic!("escape `{evil}` must be refused");
        };
        assert!(
            matches!(error, prax_contract::error::Error::SecurityDenied { .. }),
            "escape is a security refusal"
        );
    }
}

#[test]
fn ambiguous_edit_refuses_instead_of_guessing() {
    let root = temp_root("edit");
    write_of(&root).invoke(serde_json::json!({
        "path": "twice.txt", "content": "same same"
    }));
    let outcome = edit_of(&root).invoke(serde_json::json!({
        "path": "twice.txt", "old": "same", "new": "once"
    }));
    let ToolOutcome::Failed { .. } = outcome else {
        panic!("two matches must refuse");
    };
    // The file is untouched.
    let recheck = read_of(&root).invoke(serde_json::json!({ "path": "twice.txt" }));
    assert!(format!("{recheck:?}").contains("same same"));
}

#[test]
fn unique_edit_applies_atomically() {
    let root = temp_root("edit-unique");
    write_of(&root).invoke(serde_json::json!({
        "path": "code.rs", "content": "fn main() { todo!() }"
    }));
    let outcome = edit_of(&root).invoke(serde_json::json!({
        "path": "code.rs", "old": "todo!()", "new": "unimplemented!()"
    }));
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    let recheck = read_of(&root).invoke(serde_json::json!({ "path": "code.rs" }));
    assert!(format!("{recheck:?}").contains("unimplemented!()"));
}

#[test]
fn register_all_installs_three_tools() {
    let registry = ToolRegistryService::new();
    register_all(&registry, temp_root("register")).expect("registers");
    let names: Vec<String> = registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert_eq!(
        names,
        vec!["tool-files/edit", "tool-files/read", "tool-files/write"],
        "sorted namespace order: {names:?}"
    );
}
