use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::model::App;

// The desktop's Mercury dark palette, adapted to terminal surfaces.
const BG: Color = Color::Rgb(13, 17, 23);
pub(super) const PANEL: Color = Color::Rgb(22, 27, 34);
pub(super) const INK: Color = Color::Rgb(230, 237, 243);
pub(super) const MUTED: Color = Color::Rgb(125, 133, 144);
pub(super) const GREEN: Color = Color::Rgb(79, 158, 94);
pub(super) const BORDER: Color = Color::Rgb(48, 54, 61);
pub(super) const RED: Color = Color::Rgb(248, 81, 73);

pub(super) fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(BG).fg(INK)),
        area,
    );
    if area.width < 12 || area.height < 6 {
        frame.render_widget(
            Paragraph::new("Mercury\nResize to chat\nCtrl+Q exits")
                .style(Style::default().fg(GREEN)),
            area,
        );
        return;
    }
    let width = area.width.min(112);
    let area = Rect::new(
        area.x + (area.width - width) / 2,
        area.y,
        width,
        area.height,
    );
    let editor_width = area.width.saturating_sub(4).max(1);
    let (draft, cursor) = wrap(
        &app.editor.text,
        editor_width as usize,
        Some(app.editor.cursor),
    );
    let max_composer = area.height.saturating_sub(5).clamp(3, 9);
    let composer_height = (draft.len() as u16)
        .saturating_add(2)
        .clamp(3, max_composer);
    let header_height = if area.height >= 12 { 3 } else { 1 };
    let layout = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .split(area);
    header(frame, layout[0], app);
    transcript(frame, layout[1], app);
    status(frame, layout[2], app);
    composer(frame, layout[3], app, draft, cursor);
    footer(frame, layout[4]);
    if app.requests.open {
        super::request_view::draw(frame, area, app);
    }
    if app.help {
        help(frame, area);
    }
}

fn header(frame: &mut Frame, area: Rect, app: &App) {
    let brand = Line::from(vec![
        Span::styled(" ◈ ", Style::default().fg(GREEN)),
        Span::styled(
            "M E R C U R Y",
            Style::default().fg(INK).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  /  terminal", Style::default().fg(MUTED)),
    ]);
    frame.render_widget(
        Paragraph::new(brand),
        Rect::new(area.x, area.y, area.width, 1),
    );
    if area.height < 3 {
        return;
    }
    let session = app
        .session
        .as_deref()
        .map(|s| short(s, 22))
        .unwrap_or_else(|| "new conversation".into());
    let context = format!(" {}  ·  {}", short(&app.profile, 24), session);
    frame.render_widget(
        Paragraph::new(context).style(Style::default().fg(MUTED)),
        Rect::new(area.x, area.y + 1, area.width, 1),
    );
    frame.render_widget(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(BORDER)),
        area,
    );
}

fn transcript(frame: &mut Frame, area: Rect, app: &mut App) {
    app.viewport_height = area.height as usize;
    if area.is_empty() {
        return;
    }
    if app.messages.is_empty() {
        welcome(frame, area);
        return;
    }
    let width = area.width.saturating_sub(4).max(1) as usize;
    let mut lines = Vec::new();
    for message in &app.messages {
        let (name, color) = if message.failed {
            ("NOTICE", RED)
        } else if message.user {
            ("YOU", MUTED)
        } else {
            ("MERCURY", GREEN)
        };
        lines.push(Line::styled(
            format!("  {name}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        if message.text.is_empty() && app.busy {
            lines.push(Line::styled("  Working on it…", Style::default().fg(MUTED)));
        } else {
            for text in wrap(&message.text, width, None).0 {
                lines.push(Line::styled(
                    format!("  {text}"),
                    Style::default().fg(if message.failed { RED } else { INK }),
                ));
            }
        }
        lines.push(Line::raw(""));
    }
    app.max_scroll = lines.len().saturating_sub(area.height as usize);
    app.scroll = if app.follow {
        app.max_scroll
    } else {
        app.scroll.min(app.max_scroll)
    };
    let visible: Vec<_> = lines
        .into_iter()
        .skip(app.scroll)
        .take(area.height as usize)
        .collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn welcome(frame: &mut Frame, area: Rect) {
    let top = area.y + area.height.saturating_sub(8) / 2;
    let mut lines = vec![
        Line::styled("◈", Style::default().fg(GREEN).add_modifier(Modifier::BOLD)),
        Line::raw(""),
        Line::styled(
            "Welcome to Mercury",
            Style::default().fg(INK).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            "A thoughtful assistant, right here.",
            Style::default().fg(MUTED),
        ),
    ];
    if area.width >= 42 && area.height >= 9 {
        lines.extend([
            Line::raw(""),
            Line::styled("Ask a question. Explore an idea.", Style::default().fg(INK)),
            Line::styled("Make something worth sharing.", Style::default().fg(MUTED)),
            Line::raw(""),
            Line::styled(
                "Type below to begin  ·  F1 for help",
                Style::default().fg(GREEN),
            ),
        ]);
    }
    frame.render_widget(
        Paragraph::new(lines).alignment(Alignment::Center),
        Rect::new(area.x, top, area.width, area.bottom().saturating_sub(top)),
    );
}

fn status(frame: &mut Frame, area: Rect, app: &App) {
    if !app.requests.items.is_empty() && !app.requests.open {
        frame.render_widget(
            Paragraph::new(format!(
                " ! {} pending request(s) · F2 to review",
                app.requests.items.len()
            ))
            .style(Style::default().fg(GREEN)),
            area,
        );
        return;
    }
    let icon = if app.busy {
        ["◐", "◓", "◑", "◒"][(app.tick / 2) % 4]
    } else if app.connected {
        "●"
    } else {
        "○"
    };
    let color = if app.connected { GREEN } else { RED };
    let mut spans = vec![
        Span::styled(format!(" {icon} "), Style::default().fg(color)),
        Span::styled(
            short(&app.status, area.width.saturating_sub(5) as usize),
            Style::default().fg(MUTED),
        ),
    ];
    if !app.follow && area.width >= 52 {
        spans = vec![Span::styled(
            " ↑ Reading history  ·  Ctrl+End to follow",
            Style::default().fg(GREEN),
        )];
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn composer(frame: &mut Frame, area: Rect, app: &App, draft: Vec<String>, cursor: (usize, usize)) {
    let title = if app.busy {
        " Draft · waiting for response "
    } else {
        " Message "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if app.connected { GREEN } else { BORDER }))
        .style(Style::default().bg(PANEL))
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = Rect::new(
        inner.x + u16::from(inner.width > 1),
        inner.y,
        inner.width.saturating_sub(2).max(1),
        inner.height,
    );
    let first = cursor
        .0
        .saturating_sub(inner.height.saturating_sub(1) as usize);
    let lines: Vec<_> = draft
        .into_iter()
        .skip(first)
        .take(inner.height as usize)
        .map(Line::raw)
        .collect();
    if app.editor.text.is_empty() {
        frame.render_widget(
            Paragraph::new("Ask Mercury anything…").style(Style::default().fg(MUTED)),
            inner,
        );
    } else {
        frame.render_widget(Paragraph::new(lines).style(Style::default().fg(INK)), inner);
    }
    if !app.help && !app.requests.open && inner.height > 0 {
        frame.set_cursor_position((
            inner.x + (cursor.1 as u16).min(inner.width.saturating_sub(1)),
            inner.y + (cursor.0 - first) as u16,
        ));
    }
}

fn footer(frame: &mut Frame, area: Rect) {
    let text = if area.width >= 78 {
        " Enter send   Alt+Enter newline   Esc cancel   Ctrl+N new   F1 help   Ctrl+Q quit"
    } else if area.width >= 48 {
        " Enter send · Alt+Enter newline · F1 help · Ctrl+Q quit"
    } else {
        " Enter send · F1 help · Ctrl+Q quit"
    };
    frame.render_widget(Paragraph::new(text).style(Style::default().fg(MUTED)), area);
}

fn help(frame: &mut Frame, area: Rect) {
    let width = area.width.min(62);
    let height = area.height.min(22);
    let modal = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(GREEN))
        .style(Style::default().bg(PANEL).fg(INK))
        .title(" Mercury · keyboard guide ");
    let lines = [
        "Enter            Send message",
        "Alt+Enter        New line (also Ctrl+J)",
        "Arrow keys       Move through your draft",
        "Home / End       Start / end of line",
        "Ctrl+W / Ctrl+U   Delete word / clear line",
        "",
        "PageUp / PageDown Scroll conversation",
        "Mouse wheel      Scroll conversation",
        "Ctrl+Home / End  First / latest message",
        "",
        "Esc / Ctrl+C     Cancel active response",
        "Ctrl+N or /new   Start a new conversation",
        "F1 or /help      Open this guide",
        "F2               Review pending requests",
        "F3               Next request in review",
        "Ctrl+Q           Quit Mercury",
        "Ctrl+C           Quit when idle",
        "",
        "Press any key to close",
    ];
    frame.render_widget(Paragraph::new(lines.join("\n")).block(block), modal);
}

fn short(text: &str, width: usize) -> String {
    let text = text.replace('\n', " ");
    let text = text.as_str();
    if UnicodeWidthStr::width(text) <= width {
        return text.into();
    }
    let mut output = String::new();
    for grapheme in text.graphemes(true) {
        if UnicodeWidthStr::width(output.as_str()) + UnicodeWidthStr::width(grapheme) >= width {
            break;
        }
        output.push_str(grapheme);
    }
    if width > 0 {
        output.push('…');
    }
    output
}

/// Shared wrapping keeps the composer cursor aligned with wide glyphs and emoji.
pub(super) fn wrap(
    text: &str,
    width: usize,
    cursor: Option<usize>,
) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut lines = vec![String::new()];
    let mut column = 0;
    let mut position = (0, 0);
    for (index, grapheme) in text.grapheme_indices(true) {
        let size = UnicodeWidthStr::width(grapheme);
        if grapheme != "\n" && column + size > width && column > 0 {
            lines.push(String::new());
            column = 0;
        }
        if cursor == Some(index) {
            position = (lines.len() - 1, column);
        }
        if grapheme == "\n" {
            lines.push(String::new());
            column = 0;
        } else {
            lines
                .last_mut()
                .expect("one line always exists")
                .push_str(grapheme);
            column += size.min(width);
        }
    }
    if cursor == Some(text.len()) {
        if column >= width {
            lines.push(String::new());
            column = 0;
        }
        position = (lines.len() - 1, column);
    }
    (lines, position)
}
