//! Renderers: layout, input box, transcript, status line, dialogs.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::app::{App, Mode, SLASH_COMMANDS};
use crate::blocks::Block;

/// Render the whole app into `area`.
pub fn draw(f: &mut Frame<'_>, app: &mut App) {
    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(f.area());
    draw_transcript(f, app, chunks[0]);
    draw_input(f, app, chunks[1]);
    draw_status(f, app, chunks[2]);
    match app.mode {
        Mode::SlashMenu => draw_slash_menu(f, app, chunks[1]),
        Mode::Help => draw_help(f, f.area()),
        Mode::Input | Mode::Working => {}
    }
}

/// Per-block rendered-line cache: each transcript block's visual rows
/// are built once and reused until the block's content hash changes,
/// the wrap width changes, or the theme changes. Rebuilding the whole
/// transcript on every frame was O(all blocks) per draw.
#[derive(Debug, Default)]
pub struct RenderCache {
    /// The theme name the cache was built under.
    theme: String,
    /// The wrap width the cache was built under.
    width: u16,
    /// One entry per transcript block, oldest first.
    blocks: Vec<CachedBlock>,
    /// How many blocks the last draws rebuilt (for tests).
    pub(crate) built: usize,
}

/// One cached block: its content hash and its pre-wrapped rows
/// (including the blank separator row under it).
#[derive(Debug)]
struct CachedBlock {
    hash: u64,
    rows: Vec<Line<'static>>,
}

impl RenderCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// The transcript: blocks rendered bottom-pinned, scrollable.
fn draw_transcript(f: &mut Frame<'_>, app: &mut App, area: Rect) {
    let width = area.width;
    let height = usize::from(area.height);
    if width == 0 || height == 0 {
        return;
    }

    // Rebuild only changed blocks; a new width or theme invalidates
    // the whole cache, and truncation drops entries past a cleared
    // transcript.
    let cache = &mut app.render_cache;
    if cache.width != width || cache.theme != app.theme_name {
        cache.width = width;
        cache.theme.clone_from(&app.theme_name);
        cache.blocks.clear();
    }
    cache.blocks.truncate(app.transcript.blocks.len());
    for (index, block) in app.transcript.blocks.iter().enumerate() {
        let hash = block_hash(block);
        if cache
            .blocks
            .get(index)
            .is_some_and(|cached| cached.hash == hash)
        {
            continue;
        }
        let cached = CachedBlock {
            hash,
            rows: render_block(block, app.theme, width),
        };
        if index < cache.blocks.len() {
            cache.blocks[index] = cached;
        } else {
            cache.blocks.push(cached);
        }
        cache.built += 1;
    }

    // Select VISUAL rows bottom-up: a wrapped line occupies every row
    // it wraps to, so a wrapped tail can no longer push content off
    // the bottom (the old path picked height logical lines first and
    // wrapped after, clipping the newest content).
    let scroll = usize::from(app.transcript.scroll);
    let mut skip = scroll;
    let mut take = height;
    let mut visible: Vec<Line<'static>> = Vec::new();
    'newest_first: for cached in cache.blocks.iter().rev() {
        for row in cached.rows.iter().rev() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if take == 0 {
                break 'newest_first;
            }
            visible.push(row.clone());
            take -= 1;
        }
    }
    visible.reverse();
    f.render_widget(Paragraph::new(visible), area);
}

/// One styled character of a visual row.
#[derive(Clone)]
struct StyledChar {
    ch: char,
    style: Style,
}

/// Style `text`'s characters with `style`.
fn styled(text: &str, style: Style) -> Vec<StyledChar> {
    text.chars().map(|ch| StyledChar { ch, style }).collect()
}

/// Flatten a styled line's spans into characters.
fn styled_line(line: &Line<'_>) -> Vec<StyledChar> {
    line.spans
        .iter()
        .flat_map(|span| styled(span.content.as_ref(), span.style))
        .collect()
}

/// A character's terminal column width (control characters: 0).
fn char_width(ch: char) -> usize {
    use unicode_width::UnicodeWidthChar;
    ch.width().unwrap_or(0)
}

/// A row's total column width.
fn row_width(row: &[StyledChar]) -> usize {
    row.iter().map(|cell| char_width(cell.ch)).sum()
}

/// Wrap styled characters into visual rows of at most `width`
/// columns. Greedy word wrap: a row closes at the trailing space run
/// when the next word does not fit (the run and the continuation's
/// leading spaces are dropped); a run wider than a whole row is
/// hard-broken at the column edge.
fn wrap_chars(chars: &[StyledChar], width: usize) -> Vec<Vec<StyledChar>> {
    let width = width.max(1);
    let mut rows: Vec<Vec<StyledChar>> = Vec::new();
    let mut row: Vec<StyledChar> = Vec::new();
    let mut break_at: Option<usize> = None;
    for cell in chars {
        let w = char_width(cell.ch);
        if !row.is_empty() && row_width(&row) + w > width {
            match break_at.filter(|at| *at > 0) {
                Some(at) => {
                    // Close before the trailing space run; skip the run
                    // and the continuation's leading spaces.
                    let mut rest = row.split_off(at);
                    rows.push(std::mem::take(&mut row));
                    let mut start = 0;
                    while start < rest.len() && rest[start].ch == ' ' {
                        start += 1;
                    }
                    row = rest.split_off(start);
                }
                None => rows.push(std::mem::take(&mut row)), // hard break
            }
            break_at = None;
        }
        if cell.ch == ' ' && row.last().is_none_or(|last| last.ch != ' ') {
            break_at = Some(row.len());
        }
        row.push(cell.clone());
    }
    rows.push(row);
    rows
}

/// Lay out one logical line: `prefix` renders on the first row,
/// continuation rows carry `indent` spaces (call sites keep
/// `indent == prefix width`, so every row fits `width` columns).
fn layout_line(
    prefix: Vec<StyledChar>,
    body: &[StyledChar],
    indent: usize,
    width: usize,
) -> Vec<Vec<StyledChar>> {
    let body_width = width.saturating_sub(row_width(&prefix)).max(1);
    let mut rows = wrap_chars(body, body_width);
    if let Some(first) = rows.first_mut() {
        let mut laid_out = prefix;
        laid_out.append(first);
        *first = laid_out;
    }
    for row in rows.iter_mut().skip(1) {
        let mut laid_out = styled(&" ".repeat(indent), Style::default());
        laid_out.append(row);
        *row = laid_out;
    }
    rows
}

/// Group styled characters back into spans.
fn rows_to_lines(rows: Vec<Vec<StyledChar>>) -> Vec<Line<'static>> {
    rows.into_iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for cell in row {
                match spans.last_mut() {
                    Some(last) if last.style == cell.style => last.content.to_mut().push(cell.ch),
                    _ => spans.push(Span::styled(cell.ch.to_string(), cell.style)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// Tabs render as four spaces (the wrapper measures columns).
fn expand_tabs(text: &str) -> String {
    text.replace('\t', "    ")
}

/// Render one transcript block into pre-wrapped visual rows, ending
/// with the blank separator row under it.
fn render_block(block: &Block, theme: crate::theme::Theme, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width).max(1);
    let mut rows: Vec<Vec<StyledChar>> = Vec::new();
    match block {
        Block::User(text) => {
            let prefix = styled(
                "❯ ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            );
            let body = styled(&expand_tabs(text), Style::default().fg(theme.text));
            rows.extend(layout_line(prefix, &body, 2, width));
        }
        Block::Assistant(text) => {
            // Fence state rides the line loop: diff coloring applies
            // inside a fenced block only, so `- ` bullets outside one
            // keep their bullet rendering.
            let mut fence = Fence::Outside;
            for line in expand_tabs(text).lines() {
                let rendered = render_markdown_line(line, theme, fence);
                if line.trim_start().starts_with("```") {
                    fence = if fence == Fence::Inside {
                        Fence::Outside
                    } else {
                        Fence::Inside
                    };
                }
                rows.extend(layout_line(Vec::new(), &styled_line(&rendered), 0, width));
            }
        }
        Block::Thinking(text) => {
            let style = Style::default()
                .fg(theme.dim)
                .add_modifier(Modifier::ITALIC);
            let prefix = styled("✻ ", style);
            let body = styled(&expand_tabs(text), style);
            rows.extend(layout_line(prefix, &body, 2, width));
        }
        Block::ToolCall {
            name,
            summary,
            body,
            expanded,
        } => {
            let tool_bold = Style::default().fg(theme.tool).add_modifier(Modifier::BOLD);
            let mut header = styled(&format!("{name}("), tool_bold);
            header.extend(styled(summary, Style::default().fg(theme.dim)));
            header.extend(styled(")", tool_bold));
            rows.extend(layout_line(
                styled("⏺ ", Style::default().fg(theme.tool)),
                &header,
                2,
                width,
            ));
            if *expanded {
                for line in expand_tabs(body).lines().take(20) {
                    rows.extend(layout_line(
                        styled("  │ ", Style::default().fg(theme.dim)),
                        &styled(line, Style::default().fg(theme.dim)),
                        4,
                        width,
                    ));
                }
            }
        }
        Block::Note(text) => {
            let style = Style::default().fg(theme.dim);
            rows.extend(layout_line(
                styled("  ", style),
                &styled(&expand_tabs(text), style),
                2,
                width,
            ));
        }
    }
    rows.push(Vec::new());
    rows_to_lines(rows)
}

/// FNV-1a fingerprint of everything a block's rendering depends on:
/// its content and the tool expansion state. Theme and width live on
/// the cache itself.
fn block_hash(block: &Block) -> u64 {
    fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash
    }
    let mut hash = 0xcbf2_9ce4_8422_2325;
    match block {
        Block::User(text) => {
            hash = mix(hash, b"U");
            mix(hash, text.as_bytes())
        }
        Block::Assistant(text) => {
            hash = mix(hash, b"A");
            mix(hash, text.as_bytes())
        }
        Block::Thinking(text) => {
            hash = mix(hash, b"T");
            mix(hash, text.as_bytes())
        }
        Block::ToolCall {
            name,
            summary,
            body,
            expanded,
        } => {
            hash = mix(hash, b"C");
            hash = mix(hash, name.as_bytes());
            hash = mix(hash, summary.as_bytes());
            hash = mix(hash, body.as_bytes());
            mix(hash, if *expanded { b"1" } else { b"0" })
        }
        Block::Note(text) => {
            hash = mix(hash, b"N");
            mix(hash, text.as_bytes())
        }
    }
}

/// Whether a markdown line sits inside a fenced code block — diff
/// coloring applies there, markdown bullets do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// Outside any fence: `- ` is a markdown bullet.
    Outside,
    /// Inside a fence: `- `/`+ ` color as diff removals/additions.
    Inside,
}

/// One markdown-ish line: headers, bullets, code spans, diffs. Inside
/// a fenced block, `- `/`+ ` lines color as diff removals/additions;
/// outside one, `- ` stays a markdown bullet.
fn render_markdown_line(line: &str, theme: crate::theme::Theme, fence: Fence) -> Line<'static> {
    let trimmed = line.trim();
    if trimmed.starts_with("### ") {
        return Line::from(Span::styled(
            trimmed.to_owned(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if trimmed.starts_with("## ") || trimmed.starts_with("# ") {
        return Line::from(Span::styled(
            trimmed.to_owned(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if fence == Fence::Inside {
        if let Some(rest) = trimmed.strip_prefix("- ") {
            return Line::from(Span::styled(
                format!("- {rest}"),
                Style::default().fg(theme.error),
            ));
        }
        if let Some(rest) = trimmed.strip_prefix("+ ") {
            return Line::from(Span::styled(
                format!("+ {rest}"),
                Style::default().fg(theme.success),
            ));
        }
    }
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Line::from(vec![
            Span::styled("  • ", Style::default().fg(theme.tool)),
            Span::raw(rest.to_owned()),
        ]);
    }
    if trimmed.starts_with("```") {
        return Line::from(Span::styled(
            trimmed.to_owned(),
            Style::default().fg(theme.dim),
        ));
    }
    if trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() > 1 {
        return Line::from(Span::styled(
            trimmed.to_owned(),
            Style::default().fg(theme.success),
        ));
    }
    Line::from(Span::styled(
        line.to_owned(),
        Style::default().fg(theme.assistant),
    ))
}

/// Body columns the input line may occupy inside `area`: the box
/// width minus its two borders and the two-column `❯ ` prompt.
fn input_body_columns(area: Rect) -> usize {
    usize::from(area.width).saturating_sub(4).max(1)
}

/// Total column width of a char slice (wide chars count double;
/// control characters zero — LEDGER: the window is columns, not
/// chars, or CJK input misaligns the caret by one width).
fn chars_width(chars: &[char]) -> usize {
    chars.iter().map(|&ch| char_width(ch)).sum()
}

/// First char of the input line's on-screen window. Widths are
/// terminal columns (unicode-width), not chars. The line scrolls only
/// once it overflows the body; then the window slides back from the
/// cursor while the window up to and including the cursor char still
/// fits `body_columns` — the cursor char stays the rightmost visible
/// glyph, as in a terminal.
fn input_window_start(chars: &[char], cursor: usize, body_columns: usize) -> usize {
    if chars_width(chars) <= body_columns {
        return 0;
    }
    let mut start = cursor.min(chars.len());
    // The cursor char itself when it exists; the caret may also sit
    // at the end of the line (no char to show).
    let mut width = chars.get(start).map_or(0, |&ch| char_width(ch));
    while start > 0 {
        let previous = char_width(chars[start - 1]);
        if width + previous > body_columns {
            break;
        }
        width += previous;
        start -= 1;
    }
    start
}

/// The input row's line: `❯`, then the placeholder or the window of
/// the line around the cursor.
fn input_line(app: &App, area: Rect) -> Line<'static> {
    let theme = app.theme;
    let prompt = Span::styled(
        "❯ ",
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    );
    if app.input.is_empty() {
        return Line::from(vec![
            prompt,
            Span::styled(
                "Gõ tin nhắn, / cho lệnh, ? trợ giúp",
                Style::default().fg(theme.dim),
            ),
        ]);
    }
    let body_columns = input_body_columns(area);
    let chars: Vec<char> = app.input.chars().collect();
    let cursor = app.cursor.min(chars.len());
    let start = input_window_start(&chars, cursor, body_columns);
    // Render whole chars while they fit the body; a wide char that
    // straddles the edge is dropped (a terminal clips it anyway).
    let mut window = String::new();
    let mut used = 0;
    for &ch in &chars[start..] {
        let w = char_width(ch);
        if used + w > body_columns {
            break;
        }
        used += w;
        window.push(ch);
    }
    Line::from(vec![
        prompt,
        Span::styled(window, Style::default().fg(theme.text)),
    ])
}

/// Hardware-cursor column for the input line: the prompt offset plus
/// the cursor's column offset inside the rendered window (wide chars
/// count their full width). Every step is saturating and the column
/// is clamped to the last inner column, so no input length or box
/// size overflows u16 or walks the cursor past the border.
fn input_cursor_column(app: &App, area: Rect) -> u16 {
    let chars: Vec<char> = app.input.chars().collect();
    let cursor = app.cursor.min(chars.len());
    let body_columns = input_body_columns(area);
    let start = input_window_start(&chars, cursor, body_columns);
    let offset = u16::try_from(chars_width(&chars[start..cursor])).unwrap_or(u16::MAX);
    let last_inner = area.x.saturating_add(area.width.saturating_sub(2));
    area.x
        .saturating_add(2)
        .saturating_add(offset)
        .min(last_inner)
}

/// The input box: rounded borders, `❯`, placeholder, cursor. A line
/// longer than the box renders as a window around the cursor.
fn draw_input(f: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let box_ = WBlock::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(Style::default().fg(theme.dim));
    // The box renders normally even while a turn runs — Working
    // composes the next prompt; the spinner lives on the status line.
    f.render_widget(Paragraph::new(input_line(app, area)).block(box_), area);
    // Show the cursor at the input position when typing.
    if matches!(app.mode, Mode::Input | Mode::Working) {
        f.set_cursor_position(ratatui::layout::Position::new(
            input_cursor_column(app, area),
            area.y.saturating_add(1),
        ));
    }
}

/// The status line: model · dir · turn/step · tok total, the spinner
/// sentence while a turn runs, the queued count when prompts are
/// waiting.
fn draw_status(f: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let turn = app
        .status
        .last_turn
        .as_ref()
        .map_or_else(|| "—".to_owned(), |(t, s)| format!("turn {t}/{s} bước"));
    let mut text = format!(" {} · {} · {}", app.status.model, app.status.dir, turn);
    // The last settled turn's token total (prompt + completion); the
    // segment stays off until a provider reports usage.
    if let Some(usage) = app.status.last_usage {
        text = format!("{text} · tok ~{}", usage.input + usage.output);
    }
    // The agent's task list (the todo tool's newest session event):
    // done/total. Off until a list exists.
    if let Some((done, total)) = app.status.todo {
        text = format!("{text} · todo {done}/{total}");
    }
    // The ACTIVE permission mode (the backend's posture, `/mode`
    // steps it); off until a backend is attached.
    if let Some(mode) = &app.status.mode {
        text = format!("{text} · chế độ {mode}");
    }
    if app.mode == Mode::Working {
        let glyph = app.spinner.glyph();
        let sentence = app.spinner.sentence();
        text = format!("{text} · {glyph} {sentence}");
    }
    if !app.queue.is_empty() {
        let queued = app.queue.len();
        text = format!("{text} · queued: {queued}");
    }
    text = format!("{text} · (? trợ giúp)");
    f.render_widget(
        Paragraph::new(Span::styled(text, Style::default().fg(theme.dim))),
        area,
    );
}

/// The slash menu: a floating list above the input box.
fn draw_slash_menu(f: &mut Frame<'_>, app: &App, anchor: Rect) {
    let theme = app.theme;
    let area = Rect {
        x: anchor.x + 1,
        y: anchor
            .y
            .saturating_sub(u16::try_from(SLASH_COMMANDS.len()).unwrap_or(0) + 2),
        width: anchor.width.saturating_sub(2),
        height: u16::try_from(SLASH_COMMANDS.len()).unwrap_or(0) + 2,
    };
    let items: Vec<ListItem<'_>> = SLASH_COMMANDS
        .iter()
        .enumerate()
        .map(|(i, (name, desc, _))| {
            let style = if i == app.slash_selected {
                Style::default()
                    .fg(theme.selected)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            let label = std::format!("/{name:<8}");
            ListItem::new(Line::from(vec![
                Span::styled(label, style),
                Span::styled(*desc, Style::default().fg(theme.dim)),
            ]))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.slash_selected));
    f.render_widget(Clear, area);
    f.render_stateful_widget(
        List::new(items).block(
            WBlock::default()
                .borders(Borders::ALL)
                .border_type(ratatui::widgets::BorderType::Rounded)
                .border_style(Style::default().fg(theme.dim)),
        ),
        area,
        &mut state,
    );
}

/// The help dialog: the fixed keys, then every slash command from the
/// same table the menu offers (one source — /help cannot drift from
/// the menu).
fn draw_help(f: &mut Frame<'_>, area: Rect) {
    let theme = crate::theme::Theme::default();
    let mut text = String::from(
        "prax-tui — trợ giúp\n\
         \n\
         Enter     gửi tin nhắn\n\
         /         menu lệnh\n\
         Ctrl+O    bung/thu gọn tool block cuối\n\
         Esc       xoá input / huỷ turn\n\
         Cuộn      chuột, k/j khi chạy\n\
         Ctrl+C    thoát\n\
         \n\
         Lệnh:\n",
    );
    for (name, description, _) in SLASH_COMMANDS {
        // `write!` to a String is infallible; the Result is discarded.
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("  /{name:<8} {description}\n"));
    }
    let lines = u16::try_from(text.lines().count()).unwrap_or(u16::MAX);
    let h = lines.saturating_add(2); // + the two border rows
    // Wide enough for the longest line (the widest command row) —
    // a narrower box clips commands off screen while the slash
    // menu still offers them.
    let w = 46;
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w.min(area.width),
        height: h.min(area.height),
    };
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(theme.text))
            .block(
                WBlock::default()
                    .borders(Borders::ALL)
                    .border_type(ratatui::widgets::BorderType::Rounded)
                    .border_style(Style::default().fg(theme.accent)),
            ),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> Vec<StyledChar> {
        styled(text, Style::default())
    }

    fn text_of(row: &[StyledChar]) -> String {
        row.iter().map(|cell| cell.ch).collect()
    }

    #[test]
    fn wrap_breaks_at_spaces_not_mid_word() {
        let rows = wrap_chars(&plain("một hai ba bốn"), 8);
        let text: Vec<String> = rows.iter().map(|r| text_of(r)).collect();
        assert_eq!(text, ["một hai", "ba bốn"], "words stay whole: {text:?}");
        for row in &rows {
            assert!(row_width(row) <= 8, "row fits width: {:?}", text_of(row));
        }
    }

    #[test]
    fn wrap_hard_breaks_words_wider_than_a_row() {
        let rows = wrap_chars(&plain("abcdefghij"), 4);
        let text: Vec<String> = rows.iter().map(|r| text_of(r)).collect();
        assert_eq!(text, ["abcd", "efgh", "ij"], "hard break at edge: {text:?}");
    }

    #[test]
    fn wrap_preserves_style_across_the_break() {
        let mut chars = plain("aa ");
        chars.extend(styled(
            "bbbb",
            Style::default().fg(ratatui::style::Color::Red),
        ));
        let rows = wrap_chars(&chars, 4);
        assert_eq!(rows.len(), 2);
        // the continuation row's chars keep the red style
        assert!(
            rows[1]
                .iter()
                .all(|cell| cell.style.fg == Some(ratatui::style::Color::Red))
        );
    }

    #[test]
    fn wrap_counts_wide_chars_double() {
        // 3 CJK chars = 6 columns; width 4 → 2 chars per row
        let rows = wrap_chars(&plain("中中中"), 4);
        let text: Vec<String> = rows.iter().map(|r| text_of(r)).collect();
        assert_eq!(text, ["中中", "中"], "CJK wraps by column width: {text:?}");
    }

    #[test]
    fn wrap_empty_body_is_one_empty_row() {
        let rows = wrap_chars(&plain(""), 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_empty());
    }

    #[test]
    fn layout_prefixes_first_row_and_indents_continuations() {
        let rows = layout_line(
            styled("❯ ", Style::default()),
            &plain("word ".repeat(10).trim_end()),
            2,
            12,
        );
        assert!(text_of(&rows[0]).starts_with('❯'), "prefix on first row");
        for row in rows.iter().skip(1) {
            assert!(text_of(row).starts_with("  "), "continuation indented");
            assert!(row_width(row) <= 12, "continuation fits width");
        }
    }

    #[test]
    fn cache_rebuilds_only_changed_blocks() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        app.transcript.note("hai");
        app.transcript.note("ba");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 3, "first draw builds all");
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(
            app.render_cache.built, 0,
            "unchanged content rebuilds nothing"
        );
        app.transcript.note("bốn");
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 1, "only the new block builds");
        app.transcript.toggle_last_tool();
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 0, "no tool block to toggle");
    }

    #[test]
    fn cache_rebuilds_expanded_tool_block_only() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        app.transcript.tool("builtin/run", "pwd", "exit: 0");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        app.render_cache.built = 0;
        app.transcript.toggle_last_tool();
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 1, "only the toggled tool block");
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 0, "expansion cached");
    }

    #[test]
    fn cache_invalidates_on_theme_change() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        app.render_cache.built = 0;
        app.theme = crate::theme::Theme::warm();
        app.theme_name = "warm".to_owned();
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 1, "theme change rebuilds");
    }

    #[test]
    fn cache_invalidates_on_width_change() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let mut narrow = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 24))
            .expect("test terminal");
        app.render_cache.built = 0;
        narrow.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 1, "width change rewraps");
    }

    #[test]
    fn cache_trims_after_clear() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        app.transcript.note("hai");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        app.transcript = crate::blocks::Transcript::new();
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 0, "empty transcript builds nothing");
        app.transcript.note("mới");
        app.render_cache.built = 0;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        assert_eq!(app.render_cache.built, 1, "stale entries were trimmed");
    }

    /// The help dialog lists every slash command from the same table
    /// the menu offers — one source, so /help cannot drift from the
    /// menu.
    #[test]
    fn help_dialog_lists_every_slash_command_from_the_table() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.mode = Mode::Help;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        for (name, _, _) in SLASH_COMMANDS {
            assert!(
                screen.iter().any(|row| row.contains(name)),
                "/{name} is advertised in the help dialog: {screen:?}"
            );
        }
    }

    /// `/clear` followed by new content renders ONLY the new content.
    /// The key handler replaces the transcript without touching the
    /// cache; `draw_transcript` is the one place that keeps the cache
    /// in step (truncation past the transcript, per-block hash), so the
    /// invariant is pinned where it holds — on the rendered buffer,
    /// through the real `/clear` submission.
    #[test]
    fn clear_then_new_content_renders_only_the_new_content() {
        use crate::events::{KeyEvent as K, TermEvent};

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("cũ một");
        app.transcript.note("cũ hai");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        // The slash menu lands on this same `submit()` with `/clear`
        // in the input line.
        app.input = "/clear".to_owned();
        app.on_event(TermEvent::Key(K::Enter));
        app.transcript.note("mới");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            screen.iter().any(|row| row.contains("mới")),
            "the new content renders: {screen:?}"
        );
        assert!(
            !screen.iter().any(|row| row.contains("cũ")),
            "nothing from before /clear renders: {screen:?}"
        );
    }

    /// One row of the terminal buffer as plain text.
    fn buffer_row(term: &ratatui::Terminal<ratatui::backend::TestBackend>, y: u16) -> String {
        let buffer = term.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    }

    // In an 80-wide box: the caret slot convention sits at column 2
    // (right of `❯`) when the line is empty and at most on column 78,
    // the last inner column before the right border.
    const MIN_CURSOR_COLUMN: u16 = 2;
    const MAX_CURSOR_COLUMN: u16 = 78;

    /// ATTACK (hunt): the input box clipped long lines while the
    /// hardware cursor walked past the border. A line longer than the
    /// box renders as a WINDOW around the cursor: the typed tail stays
    /// on screen and the cursor column stays inside the box.
    #[test]
    fn long_input_scrolls_horizontally_with_cursor_visible() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let tail = "TAIL-END!";
        app.input = format!("{}{tail}", "x".repeat(91)); // 100 chars > 76 body columns
        app.cursor = app.input.chars().count();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let input_row = buffer_row(&term, 21);
        assert!(input_row.contains('❯'), "prompt stays visible: {input_row}");
        assert!(
            input_row.contains(tail),
            "the cursor-side tail is on screen: {input_row}"
        );
        let pos = term.get_cursor_position().expect("cursor position");
        assert!(
            pos.x >= MIN_CURSOR_COLUMN && pos.x <= MAX_CURSOR_COLUMN,
            "cursor column inside the box, before the right border: {pos:?}"
        );
    }

    /// ATTACK (hunt): the cursor column was unchecked u16 arithmetic
    /// (`area.x + 2 + prefix`). A 70k-char line renders without panic,
    /// windowed around the cursor, with the cursor clamped inside the
    /// box.
    #[test]
    fn cursor_column_math_never_overflows_u16() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let tail = "TAIL-END!";
        app.input = format!("{}{tail}", "x".repeat(69_991)); // 70_000 chars
        app.cursor = app.input.chars().count();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app))
            .expect("draw: a 70k-char input renders");
        let pos = term.get_cursor_position().expect("cursor position");
        assert!(
            pos.x >= MIN_CURSOR_COLUMN && pos.x <= MAX_CURSOR_COLUMN,
            "cursor column clamped inside the box: {pos:?}"
        );
        let input_row = buffer_row(&term, 21);
        assert!(
            input_row.contains(tail),
            "the cursor-side tail is on screen: {input_row}"
        );
    }

    /// LEDGER (round 3): the input window counted chars as columns, so
    /// CJK/wide characters misaligned the caret by one width per wide
    /// char. CJK typed past the box width: the window holds only whole
    /// wide chars and the hardware caret sits exactly at the on-screen
    /// column after the cursor char (the last inner column here).
    #[test]
    fn wide_input_windows_by_columns_and_the_caret_matches_the_screen() {
        use crate::events::{KeyEvent as K, TermEvent};

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        for _ in 0..50 {
            app.on_event(TermEvent::Key(K::Char('中')));
        }
        assert_eq!(app.cursor, 50, "the cursor counts chars");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        // 50 CJK chars are 100 columns; the 76-column body holds the
        // last 38 whole chars, so the caret lands on prompt offset 2 +
        // 76 = 78, the last inner column — not in the middle of the
        // clipped line.
        let pos = term.get_cursor_position().expect("cursor position");
        assert_eq!(
            pos.x, MAX_CURSOR_COLUMN,
            "caret at the on-screen column after the cursor char: {pos:?}"
        );
        let input_row = buffer_row(&term, 21);
        assert_eq!(
            input_row.matches('中').count(),
            38,
            "the window holds whole wide chars only: {input_row}"
        );
    }

    /// The status line renders the settled turn's token total (prompt
    /// plus completion) as `tok ~N` once usage was reported. Red on
    /// the old code: the status line carried no token segment.
    #[test]
    fn status_line_renders_the_turns_token_total_when_present() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.status.last_usage = Some(prax_contract::llm::TokenUsage {
            input: 120,
            output: 30,
            ..prax_contract::llm::TokenUsage::default()
        });
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            screen.iter().any(|row| row.contains("tok ~150")),
            "the status line shows the summed total: {screen:?}"
        );
    }

    /// No usage reported — no token segment: the line must not
    /// fabricate a `tok ~0` for providers that send nothing.
    #[test]
    fn status_line_omits_the_token_segment_without_usage() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            !screen.iter().any(|row| row.contains("tok ~")),
            "no token segment without reported usage: {screen:?}"
        );
    }

    /// The status line carries the ACTIVE permission mode once a
    /// backend is attached (the `/mode` cycle keeps it current). Red
    /// on old code: the status carried no mode segment at all.
    #[test]
    fn status_line_renders_the_active_mode_segment() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
            .expect("test terminal");

        app.status.mode = Some("plan".to_owned());
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            screen.iter().any(|row| row.contains("chế độ plan")),
            "the status line shows the active mode: {screen:?}"
        );

        app.status.mode = None;
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            !screen.iter().any(|row| row.contains("chế độ")),
            "no mode segment before a backend is attached: {screen:?}"
        );
    }
}
