//! Terminal-injection sanitizing: the one gate every non-keyboard
//! string passes before it may enter a transcript block.
//!
//! Anything the model reads or writes — tool bodies, assistant text,
//! argument summaries, notes built from them — can carry terminal
//! escape sequences (a live probe replayed an `OSC 52` clipboard
//! write, a title change and a `CSI 6n` device query byte-exact
//! through `prax-tui --resume`). [`sanitize_terminal_text`] strips
//! whole sequences so no parameter garbage survives, then drops the
//! remaining control code points; Vietnamese diacritics, emoji,
//! box-drawing and normal punctuation pass through byte-identical.
//!
//! Order matters: callers sanitize BEFORE any truncation, so a cut can
//! never split a sequence (and a sequence that runs into the end of
//! the input is consumed whole here anyway).

/// Removes every terminal escape sequence and control code point from
/// `input`, keeping only printable text, `\n` and `\t`.
///
/// Whole sequences go first, introducer through terminator, so no
/// orphan parameter bytes remain:
/// - `ESC [` plus parameter/intermediate bytes up to the final byte
///   (CSI);
/// - `ESC ]`, `ESC P`, `ESC ^`, `ESC _`, `ESC X` up to `BEL` or `ST`
///   (`ESC \`), or end of input (OSC/DCS/PM/APC/SOS strings);
/// - any other `ESC` + one byte.
///
/// Then remaining C0 controls except `\n`/`\t` (BEL, CR, NUL, …) are
/// dropped, as is the C1 range U+0080–U+009F — some terminals honor
/// those as 8-bit controls; U+009B is the 8-bit CSI and consumes its
/// parameter bytes and final byte just like `ESC [`.
#[must_use]
pub(crate) fn sanitize_terminal_text(input: &str) -> String {
    /// Which sequence body is being consumed, if any.
    #[derive(PartialEq)]
    enum Skip {
        None,
        Csi,
        String,
    }
    let mut out = String::with_capacity(input.len());
    let mut skip = Skip::None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        // ESC anywhere re-synchronizes: inside a string it only forms
        // the `ST` terminator when followed by `\`; otherwise it closes
        // any open sequence and its pair is consumed like any other
        // `ESC` + byte.
        if c == '\u{1b}' {
            if skip == Skip::String && chars.peek() == Some(&'\\') {
                chars.next();
                skip = Skip::None;
            } else {
                skip = match chars.next() {
                    Some('[') => Skip::Csi,
                    Some(']' | 'P' | '^' | '_' | 'X') => Skip::String,
                    _ => Skip::None,
                };
            }
            continue;
        }
        match skip {
            Skip::String => {
                // BEL terminates the string as well as ST does.
                if c == '\u{7}' {
                    skip = Skip::None;
                }
            }
            Skip::Csi => {
                // Parameter and intermediate bytes ride the sequence;
                // the first byte outside them is the final byte and is
                // consumed with it.
                if !matches!(c, '\u{20}'..='\u{3f}') {
                    skip = Skip::None;
                }
            }
            Skip::None => match c {
                '\n' | '\t' => out.push(c),
                '\u{9b}' => skip = Skip::Csi,
                '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{80}'..='\u{9a}' | '\u{9c}'..='\u{9f}' => {}
                _ => out.push(c),
            },
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sanitize_terminal_text;

    #[test]
    fn escape_sequences_are_removed_whole() {
        // The probed trio: OSC 52 clipboard write, OSC 0 title change,
        // CSI cursor-position report — plus an SGR.
        assert_eq!(sanitize_terminal_text("\u{1b}]52;c;eyJldmls\u{7}"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}]0;PWNED-TITLE\u{7}"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}[6n"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}[31m"), "");
        // OSC terminated by ST (ESC \) instead of BEL.
        assert_eq!(sanitize_terminal_text("\u{1b}]2;t\u{1b}\\"), "");
        // DCS / PM / APC / SOS strings.
        assert_eq!(sanitize_terminal_text("\u{1b}P1$r\u{1b}\\"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}^pm\u{1b}\\"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}_apc\u{1b}\\"), "");
        assert_eq!(sanitize_terminal_text("\u{1b}Xsos\u{1b}\\"), "");
        // Any other ESC + one byte, and a bare trailing ESC.
        assert_eq!(sanitize_terminal_text("\u{1b}7"), "");
        assert_eq!(sanitize_terminal_text("abc\u{1b}"), "abc");
    }

    #[test]
    fn sequences_cut_at_end_of_input_are_removed() {
        assert_eq!(sanitize_terminal_text("abc\u{1b}[3"), "abc");
        assert_eq!(sanitize_terminal_text("abc\u{1b}]52;c;xy"), "abc");
        assert_eq!(sanitize_terminal_text("abc\u{1b}Pdata"), "abc");
        assert_eq!(sanitize_terminal_text("abc\u{1b}"), "abc");
    }

    #[test]
    fn control_characters_are_dropped_except_newline_and_tab() {
        assert_eq!(sanitize_terminal_text("\u{7}a\u{0}b\u{1}c\rd"), "abcd");
        assert_eq!(sanitize_terminal_text("a\nb\tc"), "a\nb\tc");
        // DEL too: a control, never a letter.
        assert_eq!(sanitize_terminal_text("a\u{7f}b"), "ab");
    }

    #[test]
    fn c1_drops_and_c1_csi_consumes_like_esc_bracket() {
        // U+009B is the 8-bit CSI: the sequence body must go with it,
        // or `31m` would survive as visible text.
        assert_eq!(sanitize_terminal_text("\u{9b}31m"), "");
        assert_eq!(sanitize_terminal_text("\u{9b}2J"), "");
        // The other C1 code points drop; their plain-text tail stays.
        assert_eq!(sanitize_terminal_text("\u{85}x"), "x");
        assert_eq!(sanitize_terminal_text("\u{9d}osc\u{9c}x"), "oscx");
    }

    #[test]
    fn esc_restarts_inside_an_open_sequence() {
        // ESC aborts the open OSC and the pair behind it is a fresh CSI.
        assert_eq!(sanitize_terminal_text("\u{1b}]0;a\u{1b}[31mb\u{7}"), "b");
    }

    #[test]
    fn plain_text_is_byte_identical() {
        let vietnamese = "Tiếng Việt: ế ầ ẩ ự ơ ư đ — dấu đủ cả! 🎉 ╔═╗ ❯ ► [x] >";
        assert_eq!(sanitize_terminal_text(vietnamese), vietnamese);
        assert_eq!(sanitize_terminal_text(vietnamese).len(), vietnamese.len());
        // Idempotent, and sequences never leak into the kept text.
        let poisoned = "trước\u{1b}]52;c;x\u{7}sau\u{1b}[31mđỏ";
        let once = sanitize_terminal_text(poisoned);
        assert_eq!(sanitize_terminal_text(&once), once);
        assert_eq!(once, "trướcsauđỏ");
    }

    #[test]
    fn sandwiched_sequences_keep_their_surroundings() {
        assert_eq!(sanitize_terminal_text("trước\u{1b}[31mđỏsau"), "trướcđỏsau");
    }
}
