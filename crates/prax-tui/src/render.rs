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
        Constraint::Length(input_box_height(app, f.area().width)),
        Constraint::Length(1),
    ])
    .split(f.area());
    draw_transcript(f, app, chunks[0]);
    draw_input(f, app, chunks[1]);
    draw_status(f, app, chunks[2]);
    match app.mode {
        Mode::SlashMenu => draw_slash_menu(f, app, chunks[1]),
        Mode::Help => draw_help(f, f.area()),
        Mode::Input | Mode::Working | Mode::Transcript => {}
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

    /// How many blocks the cache holds (`Transcript::blocks`' length
    /// when current — callers gate the scroll math on this).
    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Every cached visual row, separators included.
    pub(crate) fn total_rows(&self) -> usize {
        self.blocks.iter().map(|cached| cached.rows.len()).sum()
    }

    /// Cached visual rows of blocks `0..=block` (the scroll offset
    /// that pins `block`'s last row at the viewport bottom is every
    /// row after it).
    pub(crate) fn rows_through(&self, block: usize) -> usize {
        self.blocks
            .iter()
            .take(block + 1)
            .map(|cached| cached.rows.len())
            .sum()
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
    // TRANSCRIPT SCROLL MODE: restyle the visible window's matches —
    // the cached rows carry base styles only (the search is not part
    // of a block's hash), so highlight per frame on the clones.
    if let Some(pattern) = app.search.as_deref().filter(|pattern| !pattern.is_empty()) {
        let style = Style::default()
            .fg(app.theme.selected)
            .add_modifier(Modifier::BOLD);
        visible = visible
            .into_iter()
            .map(|line| highlight_line(line, pattern, style))
            .collect();
    }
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
                // DIFF COLORING (p2): a body that looks like a diff
                // (unified hunk headers) colors its +/- lines with the
                // theme's diff pair; the rest keeps the dim pipe.
                let is_diff = body.lines().any(|line| line.trim_start().starts_with("@@"));
                for line in expand_tabs(body).lines().take(20) {
                    let style = if is_diff {
                        diff_line_style(line, theme)
                    } else {
                        Style::default().fg(theme.dim)
                    };
                    rows.extend(layout_line(
                        styled("  │ ", Style::default().fg(theme.dim)),
                        &styled(line, style),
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

/// The style for one expanded tool-body line: diff additions green,
/// removals red, hunk headers and everything else dim.
fn diff_line_style(line: &str, theme: crate::theme::Theme) -> Style {
    let trimmed = line.trim_start();
    if trimmed.starts_with('+') {
        Style::default().fg(theme.diff_add)
    } else if trimmed.starts_with('-') {
        Style::default().fg(theme.diff_del)
    } else {
        Style::default().fg(theme.dim)
    }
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

/// Body columns the input line may occupy: the box width minus its
/// two borders and the two-column `❯ ` prompt.
fn input_body_columns(width: u16) -> usize {
    usize::from(width).saturating_sub(4).max(1)
}

/// MULTI-LINE INPUT (p2): rows the input box may show — the box grows
/// one content row per logical line, capped here (then the lines
/// window).
const INPUT_MAX_ROWS: usize = 10;

/// One renderable row of the input box.
struct InputRow {
    line: Line<'static>,
}

/// The input's rows plus the caret's `(row index, column offset from
/// the prompt)`. The input splits on `\n`; each logical line renders
/// as one row, windowed around the cursor horizontally exactly like
/// the old single-line model; the box shows at most [`INPUT_MAX_ROWS`]
/// rows, windowed so the cursor's row stays visible. An empty input
/// renders the placeholder row (caret on it).
fn input_rows(app: &App, body_columns: usize) -> (Vec<InputRow>, Option<(usize, u16)>) {
    let theme = app.theme;
    let prompt_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    if app.input.is_empty() {
        return (
            vec![InputRow {
                line: Line::from(vec![
                    Span::styled("❯ ", prompt_style),
                    Span::styled(
                        "Gõ tin nhắn, / cho lệnh, ? trợ giúp",
                        Style::default().fg(theme.dim),
                    ),
                ]),
            }],
            Some((0, 0)),
        );
    }
    let chars: Vec<char> = app.input.chars().collect();
    let cursor = app.cursor.min(chars.len());
    // Char offset where each logical line starts (the `\n` ends its
    // line).
    let mut starts: Vec<usize> = Vec::new();
    let mut offset = 0;
    for line in app.input.split('\n') {
        starts.push(offset);
        offset += line.chars().count() + 1;
    }
    let cursor_line = starts
        .partition_point(|&start| start <= cursor)
        .saturating_sub(1);
    // The cap holds a WINDOW of at most [`INPUT_MAX_ROWS`] rows and
    // the cursor's row is always inside it: the window slides with the
    // cursor (anchored as far up as the cap allows) and clamps to the
    // last [`INPUT_MAX_ROWS`] lines. (fx4-tui-fixes: the old start
    // anchor rendered everything from the cursor's row down — an early
    // cursor grew the box past the cap and crushed the transcript.)
    let window_top = cursor_line
        .saturating_sub(INPUT_MAX_ROWS - 1)
        .min(starts.len().saturating_sub(INPUT_MAX_ROWS));
    let text_style = Style::default().fg(theme.text);
    let mut rows: Vec<InputRow> = Vec::new();
    let mut caret = None;
    for (index, line) in app
        .input
        .split('\n')
        .enumerate()
        .skip(window_top)
        .take(INPUT_MAX_ROWS)
    {
        let line_len = line.chars().count();
        let line_chars = &chars[starts[index]..starts[index] + line_len];
        let in_line = cursor.saturating_sub(starts[index]).min(line_len);
        let is_caret = index == cursor_line;
        let start = if is_caret {
            input_window_start(line_chars, in_line, body_columns)
        } else {
            0
        };
        // Render whole chars while they fit the body; a wide char that
        // straddles the edge is dropped (a terminal clips it anyway).
        let mut window = String::new();
        let mut used = 0;
        for &ch in &line_chars[start..] {
            let w = char_width(ch);
            if used + w > body_columns {
                break;
            }
            used += w;
            window.push(ch);
        }
        if is_caret {
            caret = Some((
                index - window_top,
                u16::try_from(chars_width(&line_chars[start..in_line])).unwrap_or(u16::MAX),
            ));
        }
        let line_spans = if index == 0 {
            vec![
                Span::styled("❯ ", prompt_style),
                Span::styled(window, text_style),
            ]
        } else {
            // Continuation rows indent under the prompt (its two
            // columns), so the caret column math holds on every row.
            vec![
                Span::styled("  ", text_style),
                Span::styled(window, text_style),
            ]
        };
        rows.push(InputRow {
            line: Line::from(line_spans),
        });
    }
    (rows, caret)
}

/// The single row the input box shows in Transcript scroll mode: the
/// key hints, or the live `/pattern` with its whole-transcript match
/// count.
fn scroll_hint_line(app: &App) -> Line<'static> {
    let theme = app.theme;
    let text = match app.search.as_deref() {
        Some("") => "/đang gõ mẫu tìm… (Enter tìm, Esc bỏ)".to_owned(),
        Some(pattern) => {
            let matches: usize = app
                .transcript
                .blocks
                .iter()
                .map(|block| count_matches(&crate::app::block_search_text(block), pattern))
                .sum();
            format!("/{pattern} — {matches} khớp (Enter nhảy, Esc bỏ)")
        }
        None => "cuộn: k/j · /tìm · Esc Esc thoát".to_owned(),
    };
    Line::from(Span::styled(text, Style::default().fg(theme.dim)))
}

/// Non-overlapping occurrence count of `pattern` in `text`.
fn count_matches(text: &str, pattern: &str) -> usize {
    if pattern.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut rest = text;
    while let Some(at) = rest.find(pattern) {
        count += 1;
        rest = &rest[at + pattern.len()..];
    }
    count
}

/// One transcript row with every `pattern` occurrence restyled
/// `style` (the scroll mode's search highlight).
fn highlight_line(line: Line<'static>, pattern: &str, style: Style) -> Line<'static> {
    let pattern: Vec<char> = pattern.chars().collect();
    if pattern.is_empty() {
        return line;
    }
    let mut chars = styled_line(&line);
    for at in 0..chars.len() {
        if chars[at..].len() >= pattern.len()
            && chars[at..at + pattern.len()]
                .iter()
                .map(|cell| cell.ch)
                .collect::<Vec<_>>()
                == pattern
        {
            for cell in &mut chars[at..at + pattern.len()] {
                cell.style = style;
            }
        }
    }
    rows_to_lines(vec![chars])
        .into_iter()
        .next()
        .unwrap_or_else(|| Line::from(String::new()))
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

/// MULTI-LINE INPUT (p2): the input chunk's height — one row per
/// visible input line plus the two borders. In Transcript scroll mode
/// the box stays one row (the hint/search line).
fn input_box_height(app: &App, width: u16) -> u16 {
    if app.mode == Mode::Transcript {
        return 3;
    }
    let (rows, _) = input_rows(app, input_body_columns(width));
    u16::try_from(rows.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
}

/// The input box: rounded borders, `❯`, placeholder, cursor. A
/// multi-line input renders one row per logical line — the box grows
/// upward, capped, windowed around the cursor; each line windows
/// horizontally like the old single line. In Transcript scroll mode
/// the box shows the hint/search row instead (no hardware caret).
fn draw_input(f: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let box_ = WBlock::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(Style::default().fg(theme.dim));
    let (rows, caret) = if app.mode == Mode::Transcript {
        (
            vec![InputRow {
                line: scroll_hint_line(app),
            }],
            None,
        )
    } else {
        input_rows(app, input_body_columns(area.width))
    };
    let lines: Vec<Line<'static>> = rows.into_iter().map(|row| row.line).collect();
    // The box renders normally even while a turn runs — Working
    // composes the next prompt; the spinner lives on the status line.
    f.render_widget(Paragraph::new(lines).block(box_), area);
    // Show the cursor at the input position when typing. The column
    // is clamped to the last inner column, so no input length or box
    // size walks the caret past the border.
    if let Some((row, column)) = caret
        && matches!(app.mode, Mode::Input | Mode::Working)
    {
        let last_inner = area.x.saturating_add(area.width.saturating_sub(2));
        let x = area
            .x
            .saturating_add(2)
            .saturating_add(column)
            .min(last_inner);
        let y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
        f.set_cursor_position(ratatui::layout::Position::new(x, y));
    }
}

/// The status line. `queued: N` LEADS (fx4-tui-fixes: appended last,
/// it was clipped off a loaded line at 80 columns exactly when the
/// operator most needed it — first is the one slot a clipped Paragraph
/// cannot hide), and an untrusted workspace's label leads right behind
/// it in the error color — the restricted posture is the frame's first
/// word, with `/mode` held to the safe cycle until `/trust`. Then
/// model · dir · turn/step · tok total, the todo list, the active
/// mode, the spinner sentence while a turn runs, and the help hint.
fn draw_status(f: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::backend::UNTRUSTED_MODE_LABEL;
    let theme = app.theme;
    let dim = Style::default().fg(theme.dim);
    let mut spans: Vec<Span<'static>> = vec![Span::styled(" ", dim)];
    let push = |spans: &mut Vec<Span<'static>>, text: String, style: Style| {
        if spans.len() > 1 {
            spans.push(Span::styled(" · ", dim));
        }
        spans.push(Span::styled(text, style));
    };
    if !app.queue.is_empty() {
        push(&mut spans, format!("queued: {}", app.queue.len()), dim);
    }
    let untrusted = app.status.mode.as_deref() == Some(UNTRUSTED_MODE_LABEL);
    if untrusted {
        let style = Style::default()
            .fg(theme.error)
            .add_modifier(Modifier::BOLD);
        push(&mut spans, format!("⚠ {UNTRUSTED_MODE_LABEL}"), style);
    }
    push(&mut spans, app.status.model.clone(), dim);
    push(&mut spans, app.status.dir.clone(), dim);
    let turn = app
        .status
        .last_turn
        .as_ref()
        .map_or_else(|| "—".to_owned(), |(t, s)| format!("turn {t}/{s} bước"));
    push(&mut spans, turn, dim);
    // The last settled turn's token total (prompt + completion); the
    // segment stays off until a provider reports usage.
    if let Some(usage) = app.status.last_usage {
        push(
            &mut spans,
            format!("tok ~{}", usage.input + usage.output),
            dim,
        );
    }
    // The agent's task list (the todo tool's newest session event):
    // done/total. Off until a list exists.
    if let Some((done, total)) = app.status.todo {
        push(&mut spans, format!("todo {done}/{total}"), dim);
    }
    // The ACTIVE permission mode (the backend's posture, `/mode`
    // steps it); off until a backend is attached. The untrusted label
    // already leads the line in its own style.
    if let Some(mode) = &app.status.mode
        && !untrusted
    {
        push(&mut spans, format!("chế độ {mode}"), dim);
    }
    if app.mode == Mode::Working {
        let glyph = app.spinner.glyph();
        let sentence = app.spinner.sentence();
        push(&mut spans, format!("{glyph} {sentence}"), dim);
    }
    push(&mut spans, "(? trợ giúp)".to_owned(), dim);
    f.render_widget(Paragraph::new(vec![Line::from(spans)]), area);
}

/// The slash menu: a floating list above the input box, showing only
/// the rows the typed filter matches (`/c` → the c-commands); a filter
/// nothing matches shows one dim note instead of rows.
fn draw_slash_menu(f: &mut Frame<'_>, app: &App, anchor: Rect) {
    let theme = app.theme;
    let rows = crate::app::filtered_slash_rows(app.input.strip_prefix('/').unwrap_or(""));
    let visible = usize::max(rows.len(), 1); // the empty list still shows its note
    let area = Rect {
        x: anchor.x + 1,
        y: anchor
            .y
            .saturating_sub(u16::try_from(visible).unwrap_or(0) + 2),
        width: anchor.width.saturating_sub(2),
        height: u16::try_from(visible).unwrap_or(0) + 2,
    };
    let selected = app.slash_selected.min(rows.len().saturating_sub(1));
    let items: Vec<ListItem<'_>> = if rows.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "không có lệnh phù hợp",
            Style::default().fg(theme.dim),
        )))]
    } else {
        rows.iter()
            .enumerate()
            .map(|(i, &row)| {
                let (name, desc, _) = SLASH_COMMANDS[row];
                let style = if i == selected {
                    Style::default()
                        .fg(theme.selected)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                };
                let label = std::format!("/{name:<8}");
                ListItem::new(Line::from(vec![
                    Span::styled(label, style),
                    Span::styled(desc, Style::default().fg(theme.dim)),
                ]))
            })
            .collect()
    };
    let mut state = ListState::default();
    state.select((!rows.is_empty()).then_some(selected));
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
         Ctrl+R    cuộn transcript (/tìm)\n\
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

    /// MULTI-LINE INPUT (p2): Shift+Enter newlines split the input
    /// into rows; the box grows upward and the hardware caret follows
    /// onto the row the cursor sits on. Red on old code: the input
    /// rendered one windowed row (`❯ một\nhai` mashed into it) and the
    /// caret stayed after the whole line.
    #[test]
    fn multi_line_input_renders_rows_and_the_caret_follows() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.input = "một\nhai".to_owned();
        app.cursor = app.input.chars().count();
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        // Two content rows inside the grown box (top border at y=19):
        // `❯ một` on row 20, `  hai` indented under it on row 21.
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let second_row = buffer_row(&term, 21);
        assert!(
            second_row.contains("  hai"),
            "the second logical line renders indented on its own row: {second_row:?}"
        );
        let pos = term.get_cursor_position().expect("cursor position");
        assert_eq!(pos.y, 21, "the caret moved onto the second row: {pos:?}");
        assert_eq!(pos.x, 5, "the caret sits after `hai` (2 + 3): {pos:?}");
    }

    /// DIFF COLORING (p2): an expanded tool body that looks like a
    /// diff colors `+` lines with `diff_add` and `-` lines with
    /// `diff_del`. Red on old code: every body line rendered dim (the
    /// `diff_add`/`diff_del` theme fields did not exist).
    #[test]
    fn tool_diff_bodies_color_add_and_del_lines() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.tool(
            "builtin/edit",
            "src/main.rs",
            "@@ -1 +1 @@\n+them dong moi\n-bot dong cu",
        );
        app.transcript.toggle_last_tool();
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let buffer = term.backend().buffer();
        let row_of = |needle: &str| {
            (0..buffer.area.height).find(|&y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains(needle)
            })
        };
        let style_at = |needle: &str, symbol: &str| {
            let y = row_of(needle).expect("the diff row renders");
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].style().fg)
                .zip((0..buffer.area.width).map(|x| buffer[(x, y)].symbol()))
                .find(|(_, sym)| sym.starts_with(symbol))
                .map(|(fg, _)| fg)
        };
        assert_eq!(
            style_at("+them dong moi", "+"),
            Some(Some(app.theme.diff_add)),
            "the + line renders in diff_add"
        );
        assert_eq!(
            style_at("-bot dong cu", "-"),
            Some(Some(app.theme.diff_del)),
            "the - line renders in diff_del"
        );
    }

    /// TRANSCRIPT SCROLL MODE: the input box shows the scroll hint,
    /// and with a live pattern the `/pattern — N khớp` count while the
    /// matching rows highlight. Red on old code: no Transcript mode
    /// rendered anything (compile-fails on HEAD).
    #[test]
    fn scroll_mode_renders_the_hint_and_match_count() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");
        app.transcript.note("một hai");
        app.mode = Mode::Transcript;
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            screen.iter().any(|row| row.contains("cuộn: k/j")),
            "the scroll hint renders: {screen:?}"
        );

        app.search = Some("một".to_owned());
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let screen: Vec<String> = (0..24).map(|y| buffer_row(&term, y)).collect();
        assert!(
            screen.iter().any(|row| row.contains("/một — 2 khớp")),
            "the match count renders: {screen:?}"
        );
        // The visible matching rows highlight with the theme's
        // selected color.
        let buffer = term.backend().buffer();
        let highlighted = (0..buffer.area.height).any(|y| {
            let text: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            text.contains("một")
                && (0..buffer.area.width)
                    .any(|x| buffer[(x, y)].style().fg == Some(app.theme.selected))
        });
        assert!(highlighted, "match rows highlight: {screen:?}");
    }

    /// fx4-tui-fixes (LOW): the row cap lost its bite when the cursor
    /// sat on an early line — the window's START was pinned at the
    /// cursor's row and everything from there rendered, so a long
    /// input with the cursor on line 2 grew the box past
    /// [`INPUT_MAX_ROWS`] and crushed the transcript. The cap now
    /// holds a WINDOW: at most [`INPUT_MAX_ROWS`] rows, the cursor's
    /// row always inside, sliding within the cap as the cursor moves.
    /// Red on old code: 15 lines with the cursor on the second rendered
    /// 14 content rows (height 16 > 12).
    #[test]
    fn multi_line_input_caps_rows_with_the_cursor_row_visible() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.input = (0..15)
            .map(|i| format!("dòng-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        // The cursor sits at the END of the second line (`dòng-1`).
        app.cursor = "dòng-0\ndòng-1".chars().count();
        assert_eq!(
            usize::from(input_box_height(&app, 80)),
            INPUT_MAX_ROWS + 2,
            "the cap holds with the cursor on an early line"
        );
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        // The window anchors at the top: the first line renders and the
        // caret sits on the box's second content row (border at y=11).
        let first_row = buffer_row(&term, 12);
        assert!(
            first_row.contains("❯ dòng-0"),
            "the window starts at the first line: {first_row:?}"
        );
        let pos = term.get_cursor_position().expect("cursor position");
        assert_eq!(pos.y, 13, "the caret is on the second content row: {pos:?}");

        // The window also slides WITHIN the cap: the cursor on the last
        // line anchors the last ten rows, the caret on the box's bottom
        // content row.
        app.cursor = app.input.chars().count();
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let pos = term.get_cursor_position().expect("cursor position");
        assert_eq!(pos.y, 21, "the caret rides the bottom content row: {pos:?}");
        let last_row = buffer_row(&term, 21);
        assert!(
            last_row.contains("dòng-14"),
            "the cursor's line is visible: {last_row:?}"
        );
        assert!(
            !last_row.contains("dòng-0"),
            "the early lines scrolled out of the window: {last_row:?}"
        );
    }

    /// fx4-tui-fixes (LOW): `queued: N` was appended at the END of the
    /// status line — behind model, dir, turn, tokens, todo, mode and
    /// the spinner sentence — so on a loaded line at 80 columns it was
    /// clipped off the screen exactly when it mattered. It now LEADS
    /// the line: the one slot a clipped Paragraph cannot hide. Red on
    /// old code: the segment was cut at the right edge.
    #[test]
    fn the_queued_count_leads_a_loaded_status_line_at_80_columns() {
        let mut app = App::new("prax-parity-verify".to_owned(), "glm-4.7".to_owned());
        app.status.last_turn = Some((12, 8));
        app.status.last_usage = Some(prax_contract::llm::TokenUsage {
            input: 120,
            output: 330,
            ..prax_contract::llm::TokenUsage::default()
        });
        app.status.todo = Some((3, 7));
        app.status.mode = Some("accept-edits".to_owned());
        app.mode = Mode::Working;
        app.queue.extend(["một".to_owned(), "hai".to_owned()]);
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let status = buffer_row(&term, 23);
        assert!(
            status.contains("queued: 2"),
            "the queued count is visible on a loaded line at 80 columns: {status:?}"
        );
        assert!(
            status.trim_start().starts_with("queued: 2"),
            "the queued segment is the FIRST segment: {status:?}"
        );
    }

    /// fx4-tui-fixes (MED): the untrusted posture's label was a dim
    /// mid-line segment — the same line that advertises `/mode`, the
    /// second exit from the restricted posture. The label now LEADS
    /// the status line in the theme's error color: the restricted
    /// posture is the frame's first word. Red on old code: the label
    /// rendered as a dim `· chế độ chưa tin cậy ·` mid-line.
    #[test]
    fn the_untrusted_label_leads_the_status_line_in_the_error_color() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.status.mode = Some("chưa tin cậy".to_owned());
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| draw(f, &mut app)).expect("draw");
        let status = buffer_row(&term, 23);
        assert!(
            status.trim_start().starts_with("⚠ chưa tin cậy"),
            "the untrusted label leads the status line: {status:?}"
        );
        // The label carries the error color, not the dim status style.
        let buffer = term.backend().buffer();
        let styled = (0..buffer.area.width)
            .map(|x| buffer[(x, 23)].clone())
            .find(|cell| cell.symbol().contains('⚠'));
        assert_eq!(
            styled.map(|cell| cell.fg),
            Some(app.theme.error),
            "the untrusted label renders in the error color: {status:?}"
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
