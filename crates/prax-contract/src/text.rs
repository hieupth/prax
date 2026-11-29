//! Plain text utilities the plugins share.

/// The largest prefix of `text` within `max_bytes`, cut back to the
/// last UTF-8 character boundary (a boundary exists at 0, so the scan
/// always terminates). No marker is appended — a caller that wants an
/// ellipsis adds it itself. A raw byte cut would panic whenever it
/// lands mid-character, including on an error path.
#[must_use]
pub fn char_safe_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_within_the_cap_passes_through_whole() {
        assert_eq!(char_safe_prefix("hello", 100), "hello");
        assert_eq!(char_safe_prefix("hello", 5), "hello");
        assert_eq!(char_safe_prefix("", 5), "");
    }

    #[test]
    fn the_cut_never_splits_a_character() {
        // "é" is two bytes: a cap landing mid-character backs up to the
        // boundary in front of it.
        assert_eq!(char_safe_prefix("aébé", 2), "a");
        assert_eq!(char_safe_prefix("aébé", 3), "aé");
        assert_eq!(char_safe_prefix("aébé", 4), "aéb");
        // "日" is three bytes: the cut keeps the whole characters that
        // fit, never a torn fragment.
        assert_eq!(char_safe_prefix("日本語", 4), "日");
        assert_eq!(char_safe_prefix("日本語", 7), "日本");
        assert_eq!(char_safe_prefix("日本語", 8), "日本");
    }

    #[test]
    fn a_zero_cap_yields_the_empty_prefix() {
        assert_eq!(char_safe_prefix("hello", 0), "");
        assert_eq!(char_safe_prefix("日本語", 2), "");
    }
}
