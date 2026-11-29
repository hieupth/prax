//! prax-durable-react-agent-loop — the agent brain: one turn from a
//! user message to a settled answer, durable across crashes.
//!
//! # What this crate is
//!
//! The `ReAct` driver. A turn is: admit the user message → steps in a loop
//! (freeze tool snapshot → assemble prompt → call the model → either run
//! the tool batch and continue, or commit the final answer and end the
//! turn). Every state transition is a session event **before** the next
//! thing happens, so a crash leaves a log whose brackets say exactly
//! where to resume — [`ReactDriver::resume`] closes dangling brackets
//! deterministically and keeps stepping.
//!
//! The **run-keeper** lives here: rate/quota failures from the model wait
//! (exponential backoff, capped, honoring the server's `Retry-After`
//! hint) and retry the *same step* until the budget runs out; context
//! overflow and fatal errors surface immediately — never a blind retry
//! (compaction runs at the turn boundary, not inside the retry loop).
//!
//! A turn that settles normally also triggers post-turn context
//! maintenance: the compactor the composition root wires (a
//! constructor argument; `None` = the inert boundary hand-built rigs
//! use) compacts the session when it has crossed the configured
//! threshold — before the turn is reported, so every surface (TUI,
//! one-shot CLI, child turns, the gateway) compacts alike without
//! carrying a trigger of its own.
//!
//! The model itself is the contract `ModelClient` seam: production streams
//! through `prax-llm-openai-provider`; tests script it (that is how
//! the chat tests run without a network).
//!
//! # Reading order
//!
//! [`driver`] — `ReactDriver`, `run_turn`, `resume`, `ModelClient`,
//! `BackoffPolicy`. The composition root constructs the driver and
//! hands it out under the contract seams: frontends drive it as a
//! `TurnDriver`, orchestration receives its `ChildTurnRunner` half —
//! neither consumer names this crate.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-durable-react-agent-loop
//! cargo clippy -p prax-durable-react-agent-loop --all-targets -- -D warnings
//! ```

pub mod driver;
