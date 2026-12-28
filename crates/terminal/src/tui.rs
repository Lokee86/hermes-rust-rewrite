//! Mercury's terminal interface. Transport ownership stays in the bridge.
mod completion;
pub(crate) mod display;
mod editor;
mod model;
mod request_view;
mod requests;
mod view;

use std::io::{self, IsTerminal};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::bridge::{Command, RequestKind, Ui};
use model::App;

/// Enter the alternate screen and restore the user's terminal on every exit path.
pub async fn run(mut ui: Ui) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("Mercury needs an interactive terminal. Use mercury-cli chat for piped input.");
    }
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    // Fullscreen owns the alternate screen, so preserving the old cursor is unnecessary.
    // Terminal::clear asks for a DSR reply, which minimal terminals may not support.
    execute!(
        io::stdout(),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0)
    )?;
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut app = App::new(&ui.profile, ui.session.as_deref());
    let mut events_open = true;
    loop {
        if app.display.redraw {
            execute!(
                io::stdout(),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
            )?;
            let size = crossterm::terminal::size()?;
            terminal.resize(ratatui::layout::Rect::new(0, 0, size.0, size.1))?;
            app.display.redraw = false;
        }
        terminal.draw(|frame| view::draw(frame, &mut app))?;
        tokio::select! {
            event = ui.events.recv(), if events_open => match event {
                Some(event) => {
                    app.receive(event);
                    // Coalesce queued stream fragments into one paint. Cap work per
                    // frame so a busy provider cannot starve input or cancellation.
                    for _ in 1..64 {
                        let Ok(next) = ui.events.try_recv() else { break };
                        app.receive(next);
                    }
                },
                None => {
                    app.disconnect();
                    events_open = false;
                }
            },
            event = input.next() => match event {
                Some(Ok(event)) => if handle_event(event, &mut app, &ui.commands)? { break; },
                Some(Err(error)) => return Err(error).context("reading terminal input"),
                None => break,
            },
            _ = tokio::signal::ctrl_c() => {
                if app.busy { send(&ui.commands, Command::Cancel, &mut app); }
                else { break; }
            },
            _ = tick.tick(), if app.busy => app.tick = app.tick.wrapping_add(1),
        }
    }
    let _ = ui.commands.send(Command::Quit);
    drop(input);
    drop(terminal);
    drop(_guard);
    if app.update {
        crate::launcher::update(false, false)?;
    }
    Ok(())
}

fn handle_event(
    event: Event,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) -> Result<bool> {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            return Ok(handle_key(key, app, commands));
        }
        Event::Paste(text) if !app.help && app.requests.open => {
            if matches!(
                app.requests.current().map(|request| &request.kind),
                Some(RequestKind::Clarification)
            ) && !app.requests.waiting
            {
                app.requests.answer.insert(&text);
            }
        }
        Event::Paste(text) if !app.help => app.editor.insert(&text),
        Event::Mouse(mouse) if app.requests.open && !app.help => match mouse.kind {
            MouseEventKind::ScrollUp => app.requests.scroll = app.requests.scroll.saturating_sub(3),
            MouseEventKind::ScrollDown => {
                app.requests.scroll = app.requests.scroll.saturating_add(3)
            }
            _ => {}
        },
        Event::Mouse(mouse) if !app.help => match mouse.kind {
            MouseEventKind::Down(crossterm::event::MouseButton::Left)
                if app.messages.is_empty() && app.editor.text.is_empty() =>
            {
                app.sections.toggle_at(mouse.row)
            }
            MouseEventKind::ScrollUp => app.scroll_up(3),
            MouseEventKind::ScrollDown => app.scroll_down(3),
            _ => {}
        },
        _ => {}
    }
    Ok(false)
}

fn navigate_help(key: KeyCode, app: &mut App) {
    match key {
        KeyCode::Down => app.help_scroll = app.help_scroll.saturating_add(1),
        KeyCode::Up => app.help_scroll = app.help_scroll.saturating_sub(1),
        KeyCode::PageDown => app.help_scroll = app.help_scroll.saturating_add(3),
        KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(3),
        KeyCode::End => app.help_scroll = usize::MAX,
        KeyCode::Home => app.help_scroll = 0,
        _ => {
            app.help = false;
            app.help_scroll = 0;
        }
    }
}

fn handle_key(
    key: KeyEvent,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    if control && matches!(key.code, KeyCode::Char('q' | 'c')) {
        return control_key(key.code, app, commands);
    }
    if app.help {
        navigate_help(key.code, app);
        return false;
    }
    if key.code == KeyCode::F(2) {
        if !app.requests.items.is_empty() {
            app.requests.open = !app.requests.open;
            if app.requests.open {
                app.requests.approve = false;
            }
        }
        return false;
    }
    if app.requests.open {
        request_key(key, app, commands);
        return false;
    }
    if app.messages.is_empty() {
        match key.code {
            KeyCode::F(4) => {
                app.sections.tools_closed = !app.sections.tools_closed;
                return false;
            }
            KeyCode::F(5) => {
                app.sections.skills_open = !app.sections.skills_open;
                return false;
            }
            _ => {}
        }
    }
    if control {
        return control_key(key.code, app, commands);
    }
    if composer_navigation(key, app) {
        return false;
    }
    draft_key(key, app, commands)
}

fn draft_key(
    key: KeyEvent,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) -> bool {
    match key.code {
        KeyCode::F(1) => app.help = true,
        KeyCode::Esc if app.busy => {
            send(commands, Command::Cancel, app);
        }
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
        {
            app.editor.insert("\n")
        }
        KeyCode::Enter => return enter(app, commands),
        KeyCode::PageUp => app.scroll_up(app.viewport_height.saturating_sub(1).max(1)),
        KeyCode::PageDown => app.scroll_down(app.viewport_height.saturating_sub(1).max(1)),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
            app.editor.insert(&c.to_string())
        }
        _ => app.editor.key(key.code),
    }
    false
}

fn composer_navigation(key: KeyEvent, app: &mut App) -> bool {
    if key
        .modifiers
        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT)
    {
        return false;
    }
    if app.completion.key(key.code, &mut app.editor) {
        return true;
    }
    match key.code {
        KeyCode::Up => app.prompt_history.navigate(&mut app.editor, true),
        KeyCode::Down => app.prompt_history.navigate(&mut app.editor, false),
        _ => false,
    }
}

fn request_key(
    key: KeyEvent,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) {
    if key.code == KeyCode::Esc {
        app.requests.open = false;
        return;
    }
    if key.code == KeyCode::F(1) {
        app.help = true;
        return;
    }
    if key.code == KeyCode::F(3) {
        app.requests.next();
        return;
    }
    if app.requests.waiting {
        return;
    }
    match key.code {
        KeyCode::PageUp => {
            app.requests.scroll = app.requests.scroll.saturating_sub(5);
            return;
        }
        KeyCode::PageDown => {
            app.requests.scroll = app.requests.scroll.saturating_add(5);
            return;
        }
        _ => {}
    }
    let clarification = matches!(
        app.requests.current().map(|request| &request.kind),
        Some(RequestKind::Clarification)
    );
    if clarification {
        answer_key(key, app, commands);
    } else {
        match key.code {
            KeyCode::Left => app.requests.approve = false,
            KeyCode::Right => app.requests.approve = true,
            KeyCode::Tab => app.requests.approve = !app.requests.approve,
            KeyCode::Enter if key.kind == KeyEventKind::Press => respond(app, commands),
            _ => {}
        }
    }
}

fn answer_key(
    key: KeyEvent,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter if control && key.kind == KeyEventKind::Press => respond(app, commands),
        KeyCode::Char('s') if control && key.kind == KeyEventKind::Press => respond(app, commands),
        KeyCode::Enter => app.requests.answer.insert("\n"),
        KeyCode::Char('j') if control => app.requests.answer.insert("\n"),
        KeyCode::Char('w') if control => app.requests.answer.delete_word(),
        KeyCode::Char('u') if control => app.requests.answer.clear_line(),
        KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
            app.requests.answer.insert(&c.to_string())
        }
        _ => app.requests.answer.key(key.code),
    }
}

fn respond(app: &mut App, commands: &tokio::sync::mpsc::UnboundedSender<Command>) {
    let Some(response) = app.requests.response() else {
        return;
    };
    let Some(request) = app.requests.current() else {
        return;
    };
    let command = Command::Respond {
        id: request.id.clone(),
        generation: request.generation,
        response,
    };
    if send(commands, command, app) {
        app.requests.waiting = true;
        app.requests.error = None;
    }
}

fn control_key(
    code: KeyCode,
    app: &mut App,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) -> bool {
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('c') if app.busy => {
            send(commands, Command::Cancel, app);
        }
        KeyCode::Char('c') => return true,
        KeyCode::Char('n') if !app.busy => {
            if send(commands, Command::New, app) {
                app.new_chat();
            }
        }
        KeyCode::Char('j') => app.editor.insert("\n"),
        KeyCode::Char('a') => app.editor.key(KeyCode::Home),
        KeyCode::Char('e') => app.editor.key(KeyCode::End),
        KeyCode::Char('u') => app.editor.clear_line(),
        KeyCode::Char('w') => app.editor.delete_word(),
        KeyCode::Home => app.scroll_up(usize::MAX),
        KeyCode::End => app.scroll_down(usize::MAX),
        _ => {}
    }
    false
}

fn enter(app: &mut App, commands: &tokio::sync::mpsc::UnboundedSender<Command>) -> bool {
    let text = app.editor.text.trim().to_owned();
    if display::command(app, &text) {
        return false;
    }
    match app.editor.text.trim() {
        "/update" if !app.busy => {
            app.update = true;
            return true;
        }
        "/quit" | "/exit" => return true,
        "/stop" | "/cancel" => {
            if app.busy {
                send(commands, Command::Cancel, app);
            }
            app.editor.clear();
        }
        "/status" | "/session" => {
            app.status = app
                .session
                .clone()
                .unwrap_or_else(|| "New conversation".into());
            app.editor.clear();
        }
        text if app.busy && crate::bridge::during_turn(text) => {
            let input = text.to_owned();
            if send(commands, Command::interactive(input.clone()), app) {
                app.prompt_history.record(&input);
                app.editor.clear();
            }
        }
        _ => submit(app, commands),
    }
    false
}

fn submit(app: &mut App, commands: &tokio::sync::mpsc::UnboundedSender<Command>) {
    if app.busy || !app.connected {
        return;
    }
    let text = app.editor.text.trim().to_owned();
    if text.is_empty() {
        return;
    }
    match text.as_str() {
        "/help" => {
            app.help = true;
            app.editor.clear();
        }
        "/new" | "/clear" | "/reset" => {
            if send(commands, Command::New, app) {
                app.new_chat();
                app.editor.clear();
            }
        }
        _ => {
            if send(commands, Command::interactive(text.clone()), app) {
                app.begin(text);
                app.editor.clear();
            }
        }
    }
}

fn send(
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
    command: Command,
    app: &mut App,
) -> bool {
    let cancelling = matches!(command, Command::Cancel);
    match commands.send(command) {
        Ok(()) => {
            if cancelling {
                app.status = "Cancelling…".into();
            }
            true
        }
        Err(_) => {
            app.disconnect();
            false
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enabling terminal input")?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )
        .context("opening Mercury terminal interface")?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            crossterm::style::ResetColor,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

#[cfg(test)]
mod tests;
