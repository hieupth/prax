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

impl ScenarioResult {
    /// A scenario that errored before assertions could run (boot
    /// failure, turn timeout, driver error, budget exhaustion):
    /// recorded as a failed row so errors can never vanish from the
    /// totals or green-light the exit code.
    #[must_use]
    pub fn errored(number: u8, name: String, turns: usize, seconds: u64, error: String) -> Self {
        Self {
            number,
            name,
            pass: false,
            turns,
            seconds,
            final_text: String::new(),
            failures: vec![error],
        }
    }
}
