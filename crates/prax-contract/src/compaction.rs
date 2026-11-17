//! The compaction summary seam: the trait the compaction engine consumes
//! and whoever can produce a summary implements (the boot-assembled LLM
//! summarizer in production, a scripted stub in tests). Contract-owned
//! so the compaction plugin and any summarizer never depend on each
//! other (audit V-05) — the same shape as the approval-bridge seam.

/// The summary seam: how the structured summary is produced. Production
/// calls the LLM; tests script it.
pub trait Summarizer: Send + Sync {
    /// Produce a structured summary of the compacted prefix.
    fn summarize(&self, events: &[crate::session::SessionEvent]) -> String;
}
