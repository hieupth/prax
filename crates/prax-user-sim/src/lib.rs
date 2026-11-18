//! prax-user-sim — Tier B of the test architecture: a deterministic
//! scripted user driving the REAL stack (real session store, real
//! checkpoint ledger, real approval, real policy, real terminal engine,
//! real builtin tools) with a scripted model — zero API calls.
//!
//! Each use case simulates a hard conversation and asserts observable
//! outcomes. Where the old unit suite verified happy paths, these tests
//! ATTACK the flows that broke real models: mid-turn tool failure,
//! permission deny, approval rejection, edit-lint loops, replay,
//! cancellation, and parallel agents sharing one stack.

/// The shared rig: real plugins + a scripted model queue.
pub mod rig;
