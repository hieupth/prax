//! The color theme: Claude Code dark by default.

use ratatui::style::Color;

/// The palette every renderer reads.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// Normal text.
    pub text: Color,
    /// Dim/grey annotations.
    pub dim: Color,
    /// The user's `❯` and bold accents.
    pub accent: Color,
    /// Assistant text.
    pub assistant: Color,
    /// Tool-call markers `⏺` and names.
    pub tool: Color,
    /// Success.
    pub success: Color,
    /// Failure.
    pub error: Color,
    /// Warning / ask.
    pub warning: Color,
    /// The selected row in menus and dialogs.
    pub selected: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::claude_dark()
    }
}

impl Theme {
    /// The Claude Code dark palette (approximated from its default
    /// terminal theme).
    #[must_use]
    pub fn claude_dark() -> Self {
        Self {
            text: Color::Gray,
            dim: Color::DarkGray,
            accent: Color::LightYellow, // the ❯ reads warm
            assistant: Color::Gray,
            tool: Color::LightCyan, // ⏺ reads cool
            success: Color::LightGreen,
            error: Color::LightRed,
            warning: Color::LightYellow,
            selected: Color::Cyan,
        }
    }

    /// A warmer alternative for /theme.
    #[must_use]
    pub fn warm() -> Self {
        Self {
            tool: Color::LightMagenta,
            accent: Color::LightRed,
            selected: Color::LightMagenta,
            ..Self::claude_dark()
        }
    }
}
