//! The working spinner: rotating glyphs and Vietnamese status
//! sentences, Claude Code style.

/// The glyph rotation, in order.
const FRAMES: [&str; 5] = ["✳", "✦", "✶", "✻", "✽"];

/// Status sentences cycled per second while a turn runs.
const SENTENCES: [&str; 6] = [
    "Đang lục tung code…",
    "Đang suy nghĩ bước tiếp theo…",
    "Đang đọc kết quả tool…",
    "Đang mài mẫn từng dòng…",
    "Đang dò lại ngữ cảnh…",
    "Đang chắt lọc câu trả lời…",
];

/// The spinner state: frame + sentence rotate on ticks.
#[derive(Debug, Default)]
pub struct Spinner {
    tick: usize,
}

impl Spinner {
    /// A fresh spinner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Advance one tick (called ~50 ms).
    pub fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
    }

    /// The current glyph (advances every 4 ticks).
    #[must_use]
    pub fn glyph(&self) -> &'static str {
        FRAMES[(self.tick / 4) % FRAMES.len()]
    }

    /// The current status sentence (advances every 40 ticks).
    #[must_use]
    pub fn sentence(&self) -> &'static str {
        SENTENCES[(self.tick / 40) % SENTENCES.len()]
    }
}
