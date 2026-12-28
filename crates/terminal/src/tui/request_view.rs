use super::{
    model::App,
    view::{BORDER, GREEN, INK, MUTED, PANEL, RED, wrap},
};
use crate::bridge::RequestKind;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

pub(super) fn draw(frame: &mut Frame, area: Rect, app: &mut App) {
    let Some(request) = app.requests.current() else {
        return;
    };
    let approval = matches!(request.kind, RequestKind::Approval { .. });
    let width = area.width.min(88);
    let height = area.height.min(30);
    let modal = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, modal);
    let title = format!(
        " {} · {}/{} ",
        if approval {
            "Approval needed"
        } else {
            "Your answer is needed"
        },
        app.requests.index + 1,
        app.requests.items.len()
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(GREEN))
        .style(Style::default().bg(PANEL).fg(INK))
        .title(title);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let sections = Layout::vertical([
        Constraint::Length(if height >= 15 { 3 } else { 1 }),
        Constraint::Min(1),
        Constraint::Length(if app.requests.error.is_some() { 2 } else { 0 }),
        Constraint::Length(if approval { 2 } else { 4 }),
        Constraint::Length(2),
    ])
    .split(inner);
    let heading = format!(
        "{}\nRequest: {} · generation {}",
        request.title,
        super::editor::clean(&request.id),
        request.generation
    );
    frame.render_widget(
        Paragraph::new(heading).style(Style::default().fg(INK).add_modifier(Modifier::BOLD)),
        sections[0],
    );
    let lines = wrap(&request.details, sections[1].width.max(1) as usize, None).0;
    app.requests.scroll = app
        .requests
        .scroll
        .min(lines.len().saturating_sub(sections[1].height as usize));
    let visible: Vec<_> = lines
        .into_iter()
        .skip(app.requests.scroll)
        .take(sections[1].height as usize)
        .map(Line::raw)
        .collect();
    frame.render_widget(
        Paragraph::new(visible).style(Style::default().fg(MUTED)),
        sections[1],
    );
    if let Some(error) = &app.requests.error {
        frame.render_widget(
            Paragraph::new(
                wrap(error, sections[2].width as usize, None)
                    .0
                    .into_iter()
                    .map(Line::raw)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().fg(RED)),
            sections[2],
        );
    }
    if approval {
        choices(frame, sections[3], app);
    } else {
        answer(frame, sections[3], app);
    }
    let hints = if app.requests.waiting {
        "Sending response…\nEsc dismisses · F2 reopens"
    } else if approval {
        "←/→ or Tab selects · Enter sends · Esc dismisses\nPgUp/PgDn details · F3 next request · F2 reopen"
    } else {
        "Ctrl+S submits · Enter new line · Esc dismisses\nPgUp/PgDn details · F3 next request · F2 reopen"
    };
    frame.render_widget(
        Paragraph::new(hints).style(Style::default().fg(MUTED)),
        sections[4],
    );
}

fn choices(frame: &mut Frame, area: Rect, app: &App) {
    let Some(request) = app.requests.current() else {
        return;
    };
    let RequestKind::Approval {
        allow_once,
        allow_deny,
    } = &request.kind
    else {
        return;
    };
    let deny = button_style(!app.requests.approve, *allow_deny, RED);
    let approve = button_style(app.requests.approve, *allow_once, GREEN);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("  Deny  ", deny),
                Span::raw("  "),
                Span::styled("  Approve once  ", approve),
            ]),
            Line::styled(
                "Applies only to this request. Nothing is approved automatically.",
                Style::default().fg(MUTED),
            ),
        ]),
        area,
    );
}

fn button_style(selected: bool, enabled: bool, color: ratatui::style::Color) -> Style {
    if !enabled {
        return Style::default().fg(BORDER);
    }
    let style = Style::default().fg(color);
    if selected {
        style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        style
    }
}

fn answer(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(GREEN))
        .title(" Your answer ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let (lines, cursor) = wrap(
        &app.requests.answer.text,
        inner.width.max(1) as usize,
        Some(app.requests.answer.cursor),
    );
    let first = cursor
        .0
        .saturating_sub(inner.height.saturating_sub(1) as usize);
    let visible: Vec<_> = lines
        .into_iter()
        .skip(first)
        .take(inner.height as usize)
        .map(Line::raw)
        .collect();
    frame.render_widget(
        Paragraph::new(visible).style(Style::default().fg(INK)),
        inner,
    );
    if !inner.is_empty() && !app.requests.waiting && !app.help {
        frame.set_cursor_position((
            inner.x + (cursor.1 as u16).min(inner.width.saturating_sub(1)),
            inner.y + (cursor.0 - first) as u16,
        ));
    }
}
