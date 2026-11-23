//! Round-2 removals are real: the never-instantiated tool plugins are
//! deleted and the unproducible `SubagentStop::Refusal` variant is gone
//! from the settlement vocabulary.

#[test]
fn dead_plugins_and_variant_are_gone() {
    use prax_contract::orchestration::SubagentStop;

    // The tool plugin wrappers (`ToolSubagentPlugin`,
    // `ToolWorkflowPlugin`, ~140 lines) were instantiated NOWHERE: the
    // live path is `OrchestrationPlugin`'s inline registration. Their
    // Cordis plugin surface must be gone from the source, not merely
    // unused — nothing may resurrect a second manager or a second
    // registration path.
    for (file, source) in [
        ("task_tool.rs", include_str!("../src/task_tool.rs")),
        ("workflow_tool.rs", include_str!("../src/workflow_tool.rs")),
    ] {
        assert!(
            !source.contains("impl Plugin for"),
            "{file} must not carry a Cordis plugin wrapper: the orchestration \
             plugin registers both tools inline"
        );
    }
    let task_tool = include_str!("../src/task_tool.rs");
    assert!(
        !task_tool.contains("ToolSubagentPlugin"),
        "the dead ToolSubagentPlugin wrapper (and its error type) is deleted"
    );
    let workflow_tool = include_str!("../src/workflow_tool.rs");
    assert!(
        !workflow_tool.contains("ToolWorkflowPlugin"),
        "the dead ToolWorkflowPlugin wrapper (and its error/input types) is deleted"
    );

    // `SubagentStop::Refusal` had no possible producer: the child-turn
    // contract (`ChildTurnReport`) cannot express a refusal, so the
    // vocabulary was dead. The live variants still round-trip on the
    // wire, and the removed one no longer deserializes into the set.
    let completed =
        serde_json::to_string(&SubagentStop::Completed).expect("a live variant serializes");
    let back: SubagentStop = serde_json::from_str(&completed).expect("a live variant round-trips");
    assert_eq!(
        back,
        SubagentStop::Completed,
        "the surviving vocabulary still round-trips: {completed}"
    );
    let refusal: Result<SubagentStop, _> = serde_json::from_str("\"Refusal\"");
    assert!(
        refusal.is_err(),
        "the dead Refusal variant is gone from the wire vocabulary"
    );
}
