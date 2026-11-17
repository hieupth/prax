//! prax-scenarios — the multi-turn coding harness: boots the stack,
//! drives scripted conversations, asserts observable outcomes.

pub mod html;
pub mod run;
pub mod scenarios;

/// One scenario's outcome.
#[derive(Debug, Clone)]
pub struct ScenarioResult {
    /// The scenario number.
    pub number: u8,
    /// The short name.
    pub name: String,
    /// Whether every assertion held.
    pub pass: bool,
    /// How many turns the conversation took.
    pub turns: usize,
    /// Duration in seconds.
    pub seconds: u64,
    /// The final assistant text (for the report).
    pub final_text: String,
    /// Assertion failures (empty when pass).
    pub failures: Vec<String>,
}
