use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::model::App;

// Default upstream dark terminal colors.
const BG: Color = Color::Rgb(16, 16, 20);
pub(super) const PANEL: Color = Color::Rgb(26, 26, 46);
pub(super) const INK: Color = Color::Rgb(255, 248, 220);
pub(super) const MUTED: Color = Color::Rgb(125, 133, 144);
pub(super) const GOLD: Color = Color::Rgb(255, 215, 0);
pub(super) const BORDER: Color = Color::Rgb(205, 127, 50);
pub(super) const RED: Color = Color::Rgb(239, 83, 80);

pub(super) fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(BG).fg(INK)),
        area,
    );
    if area.width < 12 || area.height < 6 {
        frame.render_widget(
            Paragraph::new("Mercury\nResize to chat\nCtrl+Q exits")
                .style(Style::default().fg(GOLD)),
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
    let header_height = u16::from(!app.messages.is_empty());
    let layout = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Length(u16::from(app.display.statusbar == "top")),
        Constraint::Min(0),
        Constraint::Length(u16::from(app.display.statusbar == "bottom")),
        Constraint::Length(composer_height),
        Constraint::Length(u16::from(app.display.footer)),
    ])
    .split(area);
    header(frame, layout[0], app);
    transcript(frame, layout[2], app);
    if app.display.statusbar != "off" {
        status(
            frame,
            layout[if app.display.statusbar == "top" { 1 } else { 3 }],
            app,
        );
    }
    composer(frame, layout[4], app, draft, cursor);
    if app.display.footer {
        footer(frame, layout[5]);
    }
    if !app.help && !app.requests.open {
        super::completion::draw(frame, layout[4], app);
    }
    if app.requests.open {
        super::request_view::draw(frame, area, app);
    }
    if app.help {
        help(frame, area);
    }
    app.display.apply(frame.buffer_mut());
}

fn header(frame: &mut Frame, area: Rect, app: &App) {
    if area.height > 0 {
        let label = format!(
            " Mercury  ·  {}  ·  {}",
            app.profile,
            app.session.as_deref().unwrap_or("New conversation")
        );
        frame.render_widget(Paragraph::new(label).style(Style::default().fg(GOLD)), area);
    }
}

fn transcript(frame: &mut Frame, area: Rect, app: &mut App) {
    app.viewport_height = area.height as usize;
    if area.is_empty() {
        return;
    }
    if app.messages.is_empty() {
        welcome(frame, area, app);
        return;
    }
    let width = area.width.saturating_sub(4).max(1) as usize;
    let mut lines = Vec::new();
    let mut command_row = None;
    for (index, message) in app.messages.iter().enumerate() {
        if app.command_output == Some(index) && !message.text.is_empty() && !app.busy {
            command_row = Some(lines.len());
        }
        let (name, color) = if message.failed {
            ("NOTICE", RED)
        } else if message.notice {
            ("NOTICE", MUTED)
        } else if message.user {
            ("YOU", MUTED)
        } else {
            ("MERCURY", GOLD)
        };
        lines.push(Line::styled(
            if app.display.timestamps && message.created > 0 {
                format!("  {name}  {}", super::display::timestamp(message.created))
            } else {
                format!("  {name}")
            },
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
        if !app.display.compact {
            lines.push(Line::raw(""));
        }
    }
    app.max_scroll = lines.len().saturating_sub(area.height as usize);
    if let Some(row) = command_row {
        app.scroll = row.min(app.max_scroll);
        app.follow = app.scroll == app.max_scroll;
        app.command_output = None;
    }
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

fn welcome(frame: &mut Frame, area: Rect, app: &App) {
    let palette = [GOLD, Color::Rgb(255, 191, 0), BORDER, MUTED, INK];
    let rows = crate::banner::rows(
        &app.intro,
        &app.profile,
        app.session.as_deref(),
        area.width as usize,
        area.height as usize,
    );
    let lines: Vec<_> = rows
        .into_iter()
        .map(|(tone, text)| Line::styled(text, Style::default().fg(palette[tone])))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn status(frame: &mut Frame, area: Rect, app: &App) {
    if !app.requests.items.is_empty() && !app.requests.open {
        frame.render_widget(
            Paragraph::new(format!(
                " ! {} pending request(s) · F2 to review",
                app.requests.items.len()
            ))
            .style(Style::default().fg(GOLD)),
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
    let color = if app.connected { GOLD } else { RED };
    let mut spans = vec![
        Span::styled(format!(" {icon} "), Style::default().fg(color)),
        Span::styled(
            short(&app.status, area.width.saturating_sub(5) as usize),
            Style::default().fg(MUTED),
        ),
    ];
    if !app.follow && app.max_scroll > 0 && area.width >= 52 {
        spans = vec![Span::styled(
            " ↑ Reading history  ·  Ctrl+End to follow",
            Style::default().fg(GOLD),
        )];
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn composer(frame: &mut Frame, area: Rect, app: &App, draft: Vec<String>, cursor: (usize, usize)) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(BORDER));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(" ❯").style(Style::default().fg(GOLD)), inner);
    let inner = Rect::new(
        inner.x + 3,
        inner.y,
        inner.width.saturating_sub(4).max(1),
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
            Paragraph::new("Type a message or / for commands").style(Style::default().fg(MUTED)),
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
        " / commands   Alt+Enter newline   Esc cancel   F1 for help   Ctrl+Q quit"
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
        .border_style(Style::default().fg(GOLD))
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
