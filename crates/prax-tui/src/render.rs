//! Renderers: layout, input box, transcript, status line, dialogs.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block as WBlock, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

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

/// The transcript: blocks rendered bottom-pinned, scrollable.
fn draw_transcript(f: &mut Frame<'_>, app: &mut App, area: Rect) {
    let theme = app.theme;
    let mut lines: Vec<Line<'_>> = Vec::new();
    for block in &app.transcript.blocks {
        match block {
            Block::User(text) => lines.push(Line::from(vec![
                Span::styled(
                    "❯ ",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(text.clone(), Style::default().fg(theme.text)),
            ])),
            Block::Assistant(text) => {
                for line in text.lines() {
                    lines.push(render_markdown_line(line, theme));
                }
            }
            Block::Thinking(text) => lines.push(Line::from(vec![
                Span::styled("✻ ", Style::default().fg(theme.dim)),
                Span::styled(
                    text.clone(),
                    Style::default()
                        .fg(theme.dim)
                        .add_modifier(Modifier::ITALIC),
                ),
            ])),
            Block::ToolCall {
                name,
                summary,
                body,
                expanded,
            } => {
                lines.push(Line::from(vec![
                    Span::styled("⏺ ", Style::default().fg(theme.tool)),
                    Span::styled(
                        format!("{name}("),
                        Style::default().fg(theme.tool).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(summary.clone(), Style::default().fg(theme.dim)),
                    Span::styled(
                        ")",
                        Style::default().fg(theme.tool).add_modifier(Modifier::BOLD),
                    ),
                ]));
                if *expanded {
                    for line in body.lines().take(20) {
                        lines.push(Line::from(Span::styled(
                            format!("  │ {line}"),
                            Style::default().fg(theme.dim),
                        )));
                    }
                }
            }
            Block::Note(text) => lines.push(Line::from(Span::styled(
                format!("  {text}"),
                Style::default().fg(theme.dim),
            ))),
        }
        lines.push(Line::from(""));
    }
    // Bottom-pinned with scroll: render into a virtual buffer by
    // trimming from the top.
    let scroll = usize::from(app.transcript.scroll);
    let height = usize::from(area.height);
    let total = lines.len();
    let visible_start = total.saturating_sub(height + scroll);
    let visible: Vec<Line<'_>> = lines.into_iter().skip(visible_start).take(height).collect();
    f.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), area);
}

/// One markdown-ish line: headers, bullets, code spans, diffs.
fn render_markdown_line(line: &str, theme: crate::theme::Theme) -> Line<'_> {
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
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Line::from(vec![
            Span::styled("  • ", Style::default().fg(theme.tool)),
            Span::raw(rest.to_owned()),
        ]);
    }
    if let Some(rest) = trimmed.strip_prefix("+ ") {
        return Line::from(Span::styled(
            format!("+ {rest}"),
            Style::default().fg(theme.success),
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("- ") {
        // ambiguous with bullets — checked above, so this is a diff
        let _ = rest;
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

/// The input box: rounded borders, `❯`, placeholder, cursor.
fn draw_input(f: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let box_ = WBlock::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(Style::default().fg(theme.dim));
    let inner = if app.mode == Mode::Working {
        let glyph = app.spinner.glyph();
        let sentence = app.spinner.sentence();
        Paragraph::new(Line::from(vec![
            Span::styled(format!("{glyph} "), Style::default().fg(theme.tool)),
            Span::styled(sentence.to_owned(), Style::default().fg(theme.dim)),
        ]))
    } else {
        let text = if app.input.is_empty() {
            vec![Span::styled(
                "Gõ tin nhắn, / cho lệnh, ? trợ giúp",
                Style::default().fg(theme.dim),
            )]
        } else {
            vec![Span::styled(
                app.input.clone(),
                Style::default().fg(theme.text),
            )]
        };
        let mut spans: Vec<Span<'_>> = vec![Span::styled(
            "❯ ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )];
        spans.extend(text);
        Paragraph::new(Line::from(spans))
    };
    f.render_widget(inner.block(box_), area);
    // Show the cursor at the input position when typing.
    if app.mode == Mode::Input {
        let prefix = u16::try_from(app.input.chars().take(app.cursor).count()).unwrap_or(0);
        f.set_cursor_position(ratatui::layout::Position::new(
            area.x + 2 + prefix,
            area.y + 1,
        ));
    }
}

/// The status line: model · dir · turn/step · mode.
fn draw_status(f: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let turn = app
        .status
        .last_turn
        .as_ref()
        .map_or_else(|| "—".to_owned(), |(t, s)| format!("turn {t}/{s} bước"));
    let text = format!(
        " {} · {} · {} · (? trợ giúp)",
        app.status.model, app.status.dir, turn
    );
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
        .map(|(i, (name, desc))| {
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

/// The help dialog.
fn draw_help(f: &mut Frame<'_>, area: Rect) {
    let theme = crate::theme::Theme::default();
    let text = "\
prax-tui — trợ giúp

  Enter     gửi tin nhắn
  /         menu lệnh (help · clear · theme)
  Ctrl+O    bung/thu gọn tool block cuối
  Esc       xoá input / huỷ turn
  Cuộn      chuột hoặc k/j
  Ctrl+C    thoát
";
    let h = 11;
    let w = 34;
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
