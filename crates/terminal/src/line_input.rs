//! Native interactive line editing and draft-safe asynchronous terminal output.
mod screen;
use crate::bridge::SlashCommand;
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use std::{
    io::{self, Write},
    sync::{Mutex, OnceLock},
};
use tokio::sync::mpsc::UnboundedSender;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const LIMIT: usize = 128 * 1024;
const HISTORY_LIMIT: usize = 500;
static DISPLAY: OnceLock<Mutex<Display>> = OnceLock::new();

fn display() -> &'static Mutex<Display> {
    DISPLAY.get_or_init(|| Mutex::new(Display::default()))
}

pub fn context(model: &str, profile: &str) {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    state.context = if model.is_empty() {
        visible(&clean(profile))
    } else {
        visible(&clean(&format!("{profile} · {model}")))
    };
}

pub fn status(message: &str) -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    let text = visible(&clean(message));
    if state.prefs.verbose == "off" || (state.prefs.verbose == "new" && text == state.last_status) {
        return Ok(());
    }
    state.last_status = text.clone();
    state.status = if state.prefs.compact {
        clip(&text, 32)
    } else {
        text
    };
    let log = matches!(state.prefs.verbose.as_str(), "all" | "verbose");
    let detail = state.status.clone();
    drop(state);
    if log {
        write(&format!("\n{detail}\n"))
    } else {
        write("")
    }
}

pub fn command(text: &str) -> io::Result<bool> {
    let (name, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    let reply = match name {
        "/palette" if state.screen.is_some() => {
            state.editor.replace("/".to_owned());
            state.editor.completion = None;
            drop(state);
            write("")?;
            return Ok(true);
        }
        "/redraw" => {
            if let Some(screen) = state.screen.as_mut() {
                screen.invalidate();
            }
            drop(state);
            write("")?;
            return Ok(true);
        }
        "/palette" => state.editor.commands.join("  "),
        _ => match state.prefs.setting(name, &arg.trim().to_lowercase()) {
            Some(result) => result,
            None => return Ok(false),
        },
    };
    drop(state);
    write(&format!("{reply}\n"))?;
    Ok(true)
}

/// End the open output line so a following notice does not run into a reply.
pub fn ensure_line() -> io::Result<()> {
    let open = {
        let state = display().lock().unwrap_or_else(|error| error.into_inner());
        state
            .screen
            .as_ref()
            .map_or_else(|| !state.pending.is_empty(), screen::Screen::open_line)
    };
    if open {
        write("\n")?;
    }
    Ok(())
}

/// Refresh completion names from the real gateway command catalog.
pub fn set_commands(commands: Vec<SlashCommand>) -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(screen) = state.screen.as_mut() {
        screen.catalog(commands.clone());
    }
    state.editor.commands = commands.into_iter().map(|command| command.name).collect();
    state.editor.commands.sort();
    state.editor.commands.dedup();
    state.editor.completion = None;
    drop(state);
    write("")
}

/// Print a notification or response chunk while preserving the active draft.
pub fn write(text: &str) -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    state.write_text(&mut io::stdout().lock(), text)
}

/// Clear the interactive screen using trusted terminal commands and redraw the draft.
pub fn clear() -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = io::stdout().lock();
    if let Some(screen) = state.screen.as_mut() {
        screen.reset();
    }
    write!(out, "\x1b[2J\x1b[H")?;
    state.rows.clear();
    state.prompt_row = 0;
    if state.active {
        state.draw(&mut out)?;
    }
    out.flush()
}

fn inline_requested(setting: Option<std::ffi::OsString>, term: Option<std::ffi::OsString>) -> bool {
    setting.is_some_and(|v| v == "1") || term.is_some_and(|v| v == "dumb")
}

/// Enter the screen before delivering startup history or a seeded prompt.
pub fn start(
    info: crate::banner::Info,
    profile: &str,
    session: Option<&str>,
) -> io::Result<Restore> {
    context(&info.model, profile);
    let inline = inline_requested(
        std::env::var_os("MERCURY_TUI_INLINE"),
        std::env::var_os("TERM"),
    );
    if inline {
        crate::banner::print(&info, profile, session);
    }
    enable_raw_mode()?;
    let guard = Restore;
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    state.active = true;
    let commands = crate::bridge::local_commands();
    state.editor.commands = commands.iter().map(|c| c.name.clone()).collect();
    state.editor.commands.sort();
    let mut out = io::stdout().lock();
    if !inline {
        let mut screen = screen::Screen::new(info, profile, session);
        screen.catalog(commands);
        state.screen = Some(screen);
        execute!(
            out,
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture
        )?;
    }
    execute!(out, EnableBracketedPaste)?;
    state.draw(&mut out)?;
    Ok(guard)
}

pub fn session(id: &str) {
    if let Some(screen) = display()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .screen
        .as_mut()
    {
        screen.session(id);
    }
}

pub fn busy(active: bool) -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(screen) = state.screen.as_mut() {
        screen.busy(active);
        state.draw(&mut io::stdout().lock())?;
    }
    Ok(())
}

/// Ctrl-C is forwarded so the caller decides whether to cancel or exit.
pub async fn read(lines: UnboundedSender<String>) -> io::Result<()> {
    let mut events = EventStream::new();
    loop {
        let event = tokio::select! {
            _ = lines.closed() => return Ok(()),
            event = events.next() => match event {
                Some(event) => event?,
                None => return Ok(()),
            }
        };
        if let Some(line) = accept(event)?
            && !forward_line(&lines, line)
        {
            return Ok(());
        }
    }
}

fn forward_line(lines: &UnboundedSender<String>, line: String) -> bool {
    let quit = line == "/quit";
    lines.send(line).is_ok() && !quit
}

pub struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stdout().lock();
        if state.screen.take().is_some() {
            let _ = execute!(
                out,
                crossterm::event::DisableMouseCapture,
                crossterm::style::ResetColor,
                crossterm::cursor::Show,
                crossterm::terminal::LeaveAlternateScreen
            );
        }
        state.finish(&mut out);
        let _ = execute!(out, DisableBracketedPaste);
        let _ = out.flush();
        let _ = disable_raw_mode();
    }
}

fn accept(event: Event) -> io::Result<Option<String>> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    if state.screen.is_some() {
        return state.screen_event(event, &mut io::stdout().lock());
    }
    let action = match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => state.editor.key(key),
        Event::Paste(text) => {
            state.editor.insert(&text);
            Action::Edit
        }
        Event::Resize(_, _) => Action::Edit,
        _ => return Ok(None),
    };
    let mut out = io::stdout().lock();
    state.clear(&mut out)?;
    let line = match action {
        Action::Submit => {
            let line = state.editor.submit();
            if state.prefs.timestamps {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                write!(out, "{} ", crate::display::timestamp(now))?;
            }
            write!(out, "❯ {}\r\n", visible(&line))?;
            Some(line)
        }
        Action::Interrupt => {
            write!(out, "^C\r\n")?;
            Some("\u{3}".into())
        }
        Action::Quit => {
            write!(out, "\r\n")?;
            Some("/quit".into())
        }
        Action::Clear => {
            write!(out, "\x1b[2J\x1b[H")?;
            None
        }
        Action::Edit => None,
    };
    state.draw(&mut out)?;
    out.flush()?;
    Ok(line)
}

#[derive(Default)]
struct Display {
    screen: Option<screen::Screen>,
    editor: Editor,
    active: bool,
    pending: String,
    /// Display width of every overlay row, top to bottom. Row counts are derived
    /// from these at the current width so a reflowed terminal still clears cleanly.
    rows: Vec<usize>,
    /// Index in `rows` of the prompt line the cursor rests on.
    prompt_row: usize,
    /// Fixed size for tests; otherwise the live terminal is measured.
    size: Option<(u16, u16)>,
    prefs: crate::display::Display,
    context: String,
    status: String,
    last_status: String,
}
impl Display {
    fn write_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        let text = clean(text);
        if let Some(screen) = self.screen.as_mut() {
            screen.append(&text);
            self.draw(out)?;
        } else if !self.active {
            out.write_all(text.as_bytes())?;
        } else {
            self.clear(out)?;
            self.pending.push_str(&text);
            if let Some(end) = self.pending.rfind('\n') {
                let ready: String = self.pending.drain(..=end).collect();
                out.write_all(ready.replace('\n', "\r\n").as_bytes())?;
            }
            self.draw(out)?;
        }
        out.flush()
    }

    fn finish(&mut self, out: &mut impl Write) {
        if self.active {
            let _ = self.clear(out);
            if !self.pending.is_empty() {
                let _ = write!(out, "{}\r\n", self.pending);
                self.pending.clear();
            }
            self.active = false;
            self.rows.clear();
            self.prompt_row = 0;
        }
    }

    /// Prompt columns for the live terminal, or the fixed size a test set.
    fn columns(&self) -> usize {
        let width = self
            .size
            .map(|(width, _)| width)
            .or_else(|| crossterm::terminal::size().ok().map(|(width, _)| width))
            .unwrap_or(80);
        usize::from(width.max(1))
    }

    fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        // The terminal may have reflowed this block since it was drawn, so count
        // physical rows at the current width instead of assuming one row each.
        let columns = self.columns();
        let prompt = self.prompt_row.min(self.rows.len() - 1);
        let above = rows_used(&self.rows[..=prompt], columns);
        let below = rows_used(self.rows.get(prompt + 1..).unwrap_or(&[]), columns);
        if below > 0 {
            write!(out, "\x1b[{}B", below)?;
        }
        write!(out, "\r\x1b[2K")?;
        for _ in 1..above + below {
            write!(out, "\x1b[1A\r\x1b[2K")?;
        }
        self.rows.clear();
        self.prompt_row = 0;
        Ok(())
    }

    fn status_label(&self, width: usize) -> String {
        if !self.prefs.footer || self.prefs.verbose == "off" || self.status.is_empty() {
            return crate::banner::short(&self.context, width);
        }
        let full = format!("{} · {}", self.context, self.status);
        if full.width() <= width {
            return full;
        }
        let status = match self.status.as_str() {
            "Connected to Mercury" => "Connected",
            value => value,
        };
        let context = self
            .context
            .strip_prefix("default · ")
            .unwrap_or(&self.context);
        let compact = format!("{context} · {status}");
        if compact.width() <= width {
            return compact;
        }
        crate::banner::short(status, width)
    }

    fn draw(&mut self, out: &mut impl Write) -> io::Result<()> {
        let (width, height) = self
            .size
            .or_else(|| crossterm::terminal::size().ok())
            .unwrap_or((80, 24));
        if let Some(screen) = self.screen.as_mut() {
            return screen.draw(out, &self.editor, &self.prefs, &self.status, width, height);
        }
        let columns = usize::from(width.max(4));
        self.rows.clear();
        self.prompt_row = 0;
        self.draw_pending(out, columns)?;
        let bar = self.prefs.statusbar != "off" && !self.context.is_empty();
        let bottom = bar && self.prefs.statusbar == "bottom";
        let width = columns.saturating_sub(1);
        let label = self.footer(width);
        let rule = if height >= 9 && columns >= 22 && !self.prefs.compact {
            paint("90", &"\u{2500}".repeat(width))
        } else {
            String::new()
        };
        if bar && !bottom {
            self.rows.push(display_width(&label));
            write!(out, "{label}\r\n")?;
        }
        if let Some(menu) = self.editor.hints(width)
            && height >= 10
        {
            let menu = paint("38;2;255;191;0", &menu);
            self.rows.push(display_width(&menu));
            write!(out, "{menu}\r\n")?;
        }
        if !rule.is_empty() {
            self.rows.push(width);
            write!(out, "{rule}\r\n")?;
        }
        self.prompt_row = self.rows.len();
        let (cursor, prompt_width) = self.draw_prompt(out, columns, !rule.is_empty())?;
        self.rows.push(prompt_width);
        self.draw_footer(out, &rule, bottom.then_some(label), cursor)
    }

    fn draw_pending(&mut self, out: &mut impl Write, columns: usize) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let width = columns.saturating_sub(1);
        let tail = flush_wrapped(&mut self.pending, width, out)?;
        if !tail.is_empty() {
            self.rows.push(UnicodeWidthStr::width(tail.as_str()));
            write!(out, "{tail}\r\n")?;
        }
        Ok(())
    }

    fn draw_footer(
        &mut self,
        out: &mut impl Write,
        rule: &str,
        label: Option<String>,
        cursor: usize,
    ) -> io::Result<()> {
        let mut below = 0;
        if !rule.is_empty() {
            self.rows.push(display_width(rule));
            write!(out, "\r\n{rule}")?;
            below += 1;
        }
        if let Some(label) = label {
            self.rows.push(display_width(&label));
            write!(out, "\r\n{label}")?;
            below += 1;
        }
        if below > 0 {
            write!(out, "\x1b[{}A", below)?;
        }
        write!(out, "\r\x1b[{}C", cursor + 2)?;
        out.flush()
    }

    fn draw_prompt(
        &self,
        out: &mut impl Write,
        columns: usize,
        show_hint: bool,
    ) -> io::Result<(usize, usize)> {
        let (draft, cursor) = self.editor.viewport(columns.saturating_sub(3));
        let prompt = if std::env::var_os("NO_COLOR").is_some() {
            "\u{276f}"
        } else {
            match self.prefs.skin.as_str() {
                "light" => "\x1b[38;2;125;80;0m\u{276f}\x1b[0m",
                "mint" => "\x1b[38;2;100;210;150m\u{276f}\x1b[0m",
                "blue" => "\x1b[38;2;100;170;255m\u{276f}\x1b[0m",
                _ => "\x1b[38;2;255;215;0m\u{276f}\x1b[0m",
            }
        };
        let hint = match columns {
            55.. => "Type / to browse commands, or Ctrl+P for the palette",
            29.. => "Type / to browse commands",
            _ => "/ for commands",
        };
        let draft = if self.editor.text.is_empty() && show_hint {
            paint("3;38;2;184;134;11", &clip(hint, columns - 3))
        } else {
            draft
        };
        write!(out, "{prompt} {draft}")?;
        Ok((cursor, 2 + display_width(&draft)))
    }

    fn footer(&self, width: usize) -> String {
        let label = self.status_label(width);
        let hint = "/ commands  ·  Tab complete  ·  ↑ history";
        let left = format!("☿  {label}");
        if left.width() + hint.width() + 3 > width {
            return label;
        }
        let gap = " ".repeat(width - left.width() - hint.width());
        format!(
            "{}{gap}{}",
            paint("1;38;2;255;215;0", &left),
            paint("38;2;184;134;11", hint)
        )
    }
}

/// Physical rows a set of logical rows occupies at the given column count.
fn rows_used(widths: &[usize], columns: usize) -> usize {
    let columns = columns.max(1);
    widths
        .iter()
        .map(|width| width.div_ceil(columns).max(1))
        .sum()
}

/// Display width of styled text, ignoring its CSI sequences.
fn display_width(text: &str) -> usize {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        plain.push(ch);
    }
    UnicodeWidthStr::width(plain.as_str())
}

fn paint(style: &str, s: &str) -> String {
    if std::env::var_os("NO_COLOR").is_some() {
        s.to_string()
    } else {
        format!("\x1b[{style}m{s}\x1b[0m")
    }
}

#[derive(Default)]
struct Editor {
    text: String,
    cursor: usize,
    history: Vec<String>,
    browsing: Option<usize>,
    saved: String,
    killed: String,
    commands: Vec<String>,
    completion: Option<(Vec<String>, usize)>,
}
enum Action {
    Edit,
    Submit,
    Interrupt,
    Quit,
    Clear,
}

impl Editor {
    fn insert(&mut self, input: &str) {
        // Terminals report pasted line breaks as CR, LF or CRLF; a dropped CR
        // would run pasted lines together, so keep every break as a newline.
        let mut input = clean(&input.replace("\r\n", "\n").replace('\r', "\n"));
        let end = input.floor_char_boundary(LIMIT.saturating_sub(self.text.len()));
        input.truncate(end);
        self.text.insert_str(self.cursor, &input);
        self.cursor += input.len();
        self.completion = None;
    }

    fn replace(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len())
    }

    fn left_word(&mut self) {
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .rev()
            .skip_while(|(_, g)| g.ends_with(char::is_whitespace))
            .find(|(_, g)| g.ends_with(char::is_whitespace))
            .map_or(0, |(index, g)| index + g.len());
    }

    fn right_word(&mut self) {
        self.cursor = self.text[self.cursor..]
            .grapheme_indices(true)
            .skip_while(|(_, g)| g.starts_with(char::is_whitespace))
            .find(|(_, g)| g.starts_with(char::is_whitespace))
            .map_or(self.text.len(), |(index, _)| self.cursor + index);
    }

    fn history(&mut self, down: bool) {
        if self.history.is_empty() {
            return;
        }
        let position = match self.browsing {
            None if down => return,
            None => {
                self.saved = self.text.clone();
                self.history.len() - 1
            }
            Some(n) if down && n + 1 == self.history.len() => {
                self.browsing = None;
                self.replace(self.saved.clone());
                return;
            }
            Some(n) if down => n + 1,
            Some(n) => n.saturating_sub(1),
        };
        self.browsing = Some(position);
        self.replace(self.history[position].clone());
        self.completion = None;
    }

    fn submit(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
            if self.history.len() > HISTORY_LIMIT {
                self.history.remove(0);
            }
        }
        self.cursor = 0;
        self.browsing = None;
        self.completion = None;
        self.saved.clear();
        text
    }

    fn hints(&self, width: usize) -> Option<String> {
        if !self.text.starts_with('/') || self.text.contains(char::is_whitespace) {
            return None;
        }
        let mut names = self
            .commands
            .iter()
            .filter(|c| c.starts_with(&self.text))
            .take(12);
        let first = names.next()?;
        let mut output = first.clone();
        for name in names {
            if output.width() + 2 + name.width() > width.saturating_sub(2) {
                output.push_str(" …");
                break;
            }
            output.push_str("  ");
            output.push_str(name);
        }
        Some(crate::banner::short(&output, width))
    }

    fn tab(&mut self, reverse: bool) {
        if !self.text.starts_with('/')
            || self.cursor != self.text.len()
            || self.text.ends_with(char::is_whitespace)
        {
            return;
        }
        if let Some((choices, index)) = &mut self.completion {
            *index = if reverse {
                (*index + choices.len() - 1) % choices.len()
            } else {
                (*index + 1) % choices.len()
            };
            let chosen = choices[*index].clone();
            self.replace(chosen);
            return;
        }
        let choices: Vec<_> = self
            .commands
            .iter()
            .filter(|name| name.starts_with(&self.text))
            .cloned()
            .collect();
        if choices.len() == 1 {
            self.replace(format!("{} ", choices[0]));
        } else if !choices.is_empty() {
            self.replace(choices[0].clone());
            self.completion = Some((choices, 0));
        }
    }

    fn control(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Char('a') | KeyCode::Home => self.cursor = 0,
            KeyCode::Char('e') | KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('b') => self.cursor = self.previous(),
            KeyCode::Char('f') => self.cursor = self.next(),
            KeyCode::Char('p') if self.text.is_empty() => self.insert("/"),
            KeyCode::Char('p') if self.text.starts_with('/') => self.tab(false),
            KeyCode::Char('p') => self.history(false),
            KeyCode::Char('n') => self.history(true),
            KeyCode::Char('c') => return Action::Interrupt,
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('d') if self.text.is_empty() => return Action::Quit,
            KeyCode::Char('d') => {
                let end = self.next();
                self.text.drain(self.cursor..end);
            }
            KeyCode::Char('h') => {
                let start = self.previous();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('k') => self.killed = self.text.split_off(self.cursor),
            KeyCode::Char('u') => {
                self.killed = self.text.drain(..self.cursor).collect();
                self.cursor = 0;
            }
            KeyCode::Char('w') => {
                let end = self.cursor;
                self.left_word();
                self.killed = self.text.drain(self.cursor..end).collect();
            }
            KeyCode::Char('y') => self.insert(&self.killed.clone()),
            KeyCode::Char('l') => return Action::Clear,
            KeyCode::Left => self.left_word(),
            KeyCode::Right => self.right_word(),
            _ => {}
        }
        Action::Edit
    }

    fn key(&mut self, key: KeyEvent) -> Action {
        if key.code != KeyCode::Tab && key.code != KeyCode::BackTab {
            self.completion = None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.control(key.code);
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Char('b') | KeyCode::Left => self.left_word(),
                KeyCode::Char('f') | KeyCode::Right => self.right_word(),
                KeyCode::Char('d') => {
                    let start = self.cursor;
                    self.right_word();
                    self.killed = self.text.drain(start..self.cursor).collect();
                    self.cursor = start;
                }
                KeyCode::Backspace => {
                    let end = self.cursor;
                    self.left_word();
                    self.killed = self.text.drain(self.cursor..end).collect();
                }
                _ => {}
            }
            return Action::Edit;
        }
        match key.code {
            KeyCode::Enter => return Action::Submit,
            KeyCode::Char(ch) => self.insert(&ch.to_string()),
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace => {
                let start = self.previous();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete => {
                let end = self.next();
                self.text.drain(self.cursor..end);
            }
            KeyCode::Esc
                if self.text.starts_with('/') && !self.text.contains(char::is_whitespace) =>
            {
                self.replace(String::new())
            }
            KeyCode::Up => self.history(false),
            KeyCode::Down => self.history(true),
            KeyCode::Tab => self.tab(false),
            KeyCode::BackTab => self.tab(true),
            _ => {}
        }
        Action::Edit
    }

    fn viewport(&self, width: usize) -> (String, usize) {
        // Inserting a base before a combining mark can leave the cursor
        // inside a grapheme. Only walk the prefix, never past that cursor.
        let left = visible(&self.text[..self.cursor]);
        let mut start = left.len();
        let mut cursor = 0;
        for (index, part) in left.grapheme_indices(true).rev() {
            let cells = part.width();
            if cursor + cells > width {
                break;
            }
            cursor += cells;
            start = index;
        }
        let draft = visible(&self.text);
        // If the first hidden cluster crosses the cursor, hide its marks too.
        if start == left.len() {
            start = draft
                .grapheme_indices(true)
                .find(|(i, _)| *i >= start)
                .map_or(draft.len(), |(i, _)| i);
        }
        (clip(&draft[start..], width), cursor)
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

fn visible(text: &str) -> String {
    text.replace('\n', "↵").replace('\t', "    ")
}

/// Commit complete rows to scrollback. Keep only the unfinished tail in
/// the editable overlay, so a long response never freezes at its first row.
fn flush_wrapped(pending: &mut String, width: usize, out: &mut impl Write) -> io::Result<String> {
    let mut row = String::new();
    let mut cells = 0;
    let mut consumed = 0;
    for (offset, part) in pending.grapheme_indices(true) {
        let part = if part == "\t" { "    " } else { part };
        let size = part.width();
        if cells > 0 && cells + size > width {
            write!(out, "{row}\r\n")?;
            row.clear();
            cells = 0;
            consumed = offset;
        }
        row.push_str(part);
        cells += size;
    }
    pending.drain(..consumed);
    Ok(row)
}

fn clip(text: &str, width: usize) -> String {
    let mut used = 0;
    text.graphemes(true)
        .take_while(|part| {
            used += UnicodeWidthStr::width(*part);
            used <= width
        })
        .collect()
}

pub fn draft(text: &str) -> io::Result<()> {
    let mut state = display().lock().unwrap_or_else(|e| e.into_inner());
    state.editor.insert(&clean(text));
    drop(state);
    write("")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn resize_after_inserting_before_a_combining_mark_keeps_the_cursor_in_bounds() {
        let mut editor = Editor::default();
        editor.insert("\u{301}b");
        editor.key(key(KeyCode::Home));
        editor.insert("界");
        assert_eq!(editor.viewport(1), ("b".into(), 0));
        assert_eq!(editor.viewport(3), ("界\u{301}b".into(), 2));
    }

    #[test]
    fn word_shortcuts_kill_yank_and_navigate_utf8() {
        use KeyCode::*;
        let mut editor = Editor::default();
        editor.insert("one  界面 three");
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        let ctrl = |code| KeyEvent::new(code, KeyModifiers::CONTROL);
        editor.key(ctrl(Left));
        assert_eq!(editor.cursor, "one  界面 ".len());
        editor.key(alt(Char('b')));
        assert_eq!(editor.cursor, 5);
        editor.key(alt(Left));
        assert_eq!(editor.cursor, 0);
        editor.key(ctrl(Right));
        assert_eq!(editor.cursor, 3);
        editor.key(alt(Char('d')));
        assert_eq!(editor.text, "one three");
        assert_eq!(editor.cursor, 3);
        assert_eq!(editor.killed, "  界面");
        editor.key(ctrl(Char('y')));
        editor.key(alt(Right));
        assert_eq!(editor.cursor, editor.text.len());
        editor.key(alt(Backspace));
        assert_eq!(editor.text, "one  界面 ");
        assert_eq!(editor.killed, "three");
        editor.key(ctrl(Char('w')));
        assert_eq!(editor.text, "one  ");
        assert_eq!(editor.killed, "界面 ");
        editor.key(ctrl(Home));
        editor.key(alt(Char('f')));
        assert_eq!(editor.cursor, 3);
        editor.key(ctrl(End));
        assert_eq!(editor.cursor, 5);
        assert!(matches!(editor.key(ctrl(Char('l'))), Action::Clear));
        assert!(matches!(editor.key(ctrl(Char('q'))), Action::Quit));
    }

    #[test]
    fn editing_shortcuts_respect_cluster_boundaries_and_completion_state() {
        use KeyCode::*;
        let mut editor = Editor::default();
        editor.insert("1e\u{301}2");
        editor.control(Char('a'));
        editor.control(Char('f'));
        assert_eq!(editor.cursor, 1);
        editor.control(Char('d'));
        assert_eq!(editor.text, "12");
        editor.control(Char('e'));
        editor.control(Char('b'));
        editor.control(Char('h'));
        assert_eq!((&*editor.text, editor.cursor), ("2", 0));
        editor.key(key(Delete));
        assert!(editor.text.is_empty());
        editor.commands = vec!["/foo".into(), "/fox".into(), "/fly".into()];
        editor.insert("/f");
        editor.key(key(Tab));
        assert_eq!(editor.text, "/foo");
        editor.key(key(BackTab));
        assert_eq!(editor.text, "/fly");
        editor.key(key(Tab));
        assert_eq!(editor.text, "/foo");
        editor.key(key(Left));
        editor.key(key(Tab));
        assert_eq!(editor.text, "/foo");
        assert!(editor.completion.is_none());
        editor.key(key(Esc));
        assert!(editor.text.is_empty());
        editor.insert("/foo arg");
        editor.key(key(Esc));
        assert_eq!(editor.text, "/foo arg");
        assert!(editor.hints(24).is_none());
    }

    #[test]
    fn history_and_paste_limits_preserve_the_last_complete_entry() {
        let mut editor = Editor::default();
        editor.insert(&"x".repeat(128 * 1024 - 2));
        editor.insert("a界");
        assert_eq!(editor.text.len(), 128 * 1024 - 1);
        assert!(editor.text.ends_with('a'));
        editor.insert("b");
        assert_eq!(editor.cursor, LIMIT);
        editor.submit();
        for n in 0..HISTORY_LIMIT {
            editor.insert(&n.to_string());
            editor.submit();
        }
        assert_eq!(editor.history.len(), HISTORY_LIMIT);
        assert_eq!(editor.history[0], "0");
        editor.insert(&(HISTORY_LIMIT - 1).to_string());
        editor.submit();
        editor.insert("  ");
        editor.submit();
        assert_eq!(editor.history[0], "0");
        editor.insert("draft");
        editor.control(KeyCode::Char('p'));
        assert_eq!(editor.text, (HISTORY_LIMIT - 1).to_string());
        editor.control(KeyCode::Char('n'));
        assert_eq!(editor.text, "draft");
    }

    #[test]
    fn palette_browses_without_submitting() {
        let mut editor = Editor {
            commands: vec!["/help".into(), "/model".into()],
            ..Default::default()
        };
        assert!(matches!(editor.control(KeyCode::Char('p')), Action::Edit));
        assert_eq!(editor.hints(40).unwrap(), "/help  /model");
        editor.insert("m");
        assert_eq!(editor.hints(40).unwrap(), "/model");
        editor.control(KeyCode::Char('p'));
        assert!(editor.text.starts_with("/model"));
    }

    #[test]
    fn status_shortens_context_before_connection_state() {
        let state = Display {
            context: "default · fixture-model".into(),
            status: "Connected to Mercury".into(),
            ..Default::default()
        };
        assert_eq!(state.status_label(43), "fixture-model · Connected");
        assert_eq!(state.status_label(12), "Connected");
        assert_eq!(
            state.status_label(80),
            "default · fixture-model · Connected to Mercury"
        );
    }

    #[test]
    fn streamed_lines_wrap_whole_clusters_without_reprinting_old_text() {
        let mut out = Vec::new();
        let mut pending = String::from("a界b👩‍💻e\u{301}");
        assert_eq!(
            flush_wrapped(&mut pending, 4, &mut out).unwrap(),
            "👩‍💻e\u{301}"
        );
        assert_eq!(pending, "👩‍💻e\u{301}");
        pending.push_str("abc");
        assert_eq!(flush_wrapped(&mut pending, 4, &mut out).unwrap(), "bc");
        assert_eq!(String::from_utf8(out).unwrap(), "a界b\r\n👩‍💻e\u{301}a\r\n");
    }

    #[test]
    fn grapheme_cursor_edits_preserve_unicode() {
        let mut editor = Editor::default();
        editor.insert("a👩‍🚀e\u{301}");
        editor.key(key(KeyCode::Left));
        editor.key(key(KeyCode::Backspace));
        assert_eq!(editor.text, "ae\u{301}");
        assert_eq!(editor.cursor, 1);
        editor.key(key(KeyCode::Delete));
        assert_eq!(editor.text, "a");
    }

    #[test]
    fn history_restores_the_unsubmitted_draft() {
        let mut editor = Editor::default();
        editor.insert("first");
        editor.submit();
        editor.insert("second");
        editor.submit();
        editor.insert("draft");
        editor.history(false);
        assert_eq!(editor.text, "second");
        editor.history(false);
        assert_eq!(editor.text, "first");
        editor.history(true);
        assert_eq!(editor.text, "second");
        editor.history(true);
        assert_eq!(editor.text, "draft");
    }

    #[test]
    fn completions_cycle_catalog_names_and_do_not_submit() {
        let mut editor = Editor {
            commands: vec!["/clear".into(), "/commands".into()],
            ..Default::default()
        };
        editor.insert("/c");
        editor.tab(false);
        assert_eq!(editor.text, "/clear");
        editor.tab(false);
        assert_eq!(editor.text, "/commands");
        editor.tab(true);
        assert_eq!(editor.text, "/clear");
    }

    #[test]
    fn kill_and_yank_shortcuts_work_in_the_middle() {
        let mut editor = Editor::default();
        editor.insert("one two three");
        editor.cursor = 7;
        editor.control(KeyCode::Char('w'));
        assert_eq!(editor.text, "one  three");
        editor.control(KeyCode::Char('y'));
        assert_eq!(editor.text, "one two three");
    }

    #[test]
    fn pasted_newlines_never_submit_or_inject_controls() {
        let mut editor = Editor::default();
        editor.insert("hello\nworld\x1b[2J\u{7}");
        assert_eq!(editor.text, "hello\nworld[2J");
        assert_eq!(editor.history.len(), 0);
    }

    #[test]
    fn reply_output_filters_controls_in_all_display_modes() {
        let reply = "界\x1b[2J\u{009b}0m\tend\r\u{7}\nnext\n";
        let mut inactive = Display::default();
        let mut bytes = Vec::new();
        inactive.write_text(&mut bytes, reply).unwrap();
        assert_eq!(bytes, "界[2J0m\tend\nnext\n".as_bytes());

        let mut screen = screen::Screen::new(crate::banner::Info::default(), "default", None);
        screen.reset();
        for screen in [None, Some(screen)] {
            let mut display = Display {
                screen,
                active: true,
                size: Some((80, 18)),
                ..Default::default()
            };
            bytes.clear();
            display.write_text(&mut bytes, reply).unwrap();
            let output = std::str::from_utf8(&bytes).unwrap();
            assert!(!output.contains("\x1b[2J"));
            assert!(!output.contains(['\u{009b}', '\u{7}']));
            let mut parser = vt100::Parser::new(18, 80, 0);
            parser.process(&bytes);
            let visible = parser.screen().contents();
            assert!(visible.contains("界[2J0m"), "{visible}");
            assert!(
                visible.lines().any(|line| line.ends_with("end")),
                "{visible}"
            );
            assert!(
                visible.lines().any(|line| line.trim() == "next"),
                "{visible}"
            );
        }
    }

    #[test]
    fn viewport_is_bounded_by_terminal_cells() {
        let mut editor = Editor::default();
        editor.insert("ab界👩‍🚀xyz");
        let (text, cursor) = editor.viewport(5);
        assert!(UnicodeWidthStr::width(text.as_str()) <= 5);
        assert!(cursor <= 5);
    }

    #[test]
    fn control_c_is_an_interrupt_and_control_d_only_quits_empty_input() {
        let mut editor = Editor::default();
        assert!(matches!(
            editor.control(KeyCode::Char('c')),
            Action::Interrupt
        ));
        assert!(matches!(editor.control(KeyCode::Char('d')), Action::Quit));
        editor.insert("x");
        editor.cursor = 0;
        assert!(matches!(editor.control(KeyCode::Char('d')), Action::Edit));
        assert!(editor.text.is_empty());
    }

    #[test]
    fn clearing_counts_rows_at_the_current_width() {
        // One 100-column logical row occupies three rows after the terminal is
        // narrowed to 40 columns, so the block must be erased in seven steps.
        let mut state = Display {
            rows: vec![100, 1, 79, 40],
            prompt_row: 1,
            size: Some((40, 15)),
            ..Default::default()
        };
        let mut out = Vec::new();
        state.clear(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("\x1b[2K").count(), 7);
        assert_eq!(text.matches("\x1b[1A").count(), 6);
        // Three footer rows sit below the prompt, so the cursor moves down three.
        assert!(text.starts_with("\x1b[3B"));
        assert!(state.rows.is_empty());
    }

    #[test]
    fn completions_require_a_bare_slash_name_and_paste_respects_the_byte_cap() {
        let mut editor = Editor {
            commands: vec!["abc".into(), "/a b".into()],
            ..Default::default()
        };
        editor.insert("ab");
        assert!(editor.hints(50).is_none());
        editor.replace("/a ".into());
        assert!(editor.hints(50).is_none());
        editor.replace("x".repeat(LIMIT - 3));
        editor.insert("ab界");
        assert_eq!(editor.text.len(), LIMIT - 1);
        editor.replace("界a".into());
        assert_eq!(editor.viewport(4), ("界a".into(), 3));
        editor.key(key(KeyCode::Down));
        assert_eq!(editor.text, "界a");
        editor.submit();
        editor.key(key(KeyCode::Down));
        assert!(editor.text.is_empty());
    }

    #[test]
    fn navigation_and_kill_keys_follow_grapheme_boundaries() {
        use KeyCode::*;
        let mut e = Editor::default();
        let ctrl = |c| KeyEvent::new(Char(c), KeyModifiers::CONTROL);
        e.insert("界ab");
        e.key(key(Home));
        e.key(key(Right));
        assert_eq!(e.cursor, 3);
        e.key(ctrl('k'));
        assert_eq!((&*e.text, &*e.killed), ("界", "ab"));
        e.key(ctrl('y'));
        e.key(key(Left));
        assert_eq!(e.cursor, 4);
        e.key(ctrl('u'));
        assert_eq!((&*e.text, &*e.killed, e.cursor), ("b", "界a", 0));
        e.key(key(End));
        assert_eq!(e.cursor, 1);
        e.submit();
        e.insert("draft");
        e.key(key(Up));
        assert_eq!(e.text, "b");
        e.key(key(Down));
        assert_eq!(e.text, "draft");
        assert_eq!(clip("ab界c", 4), "ab界");
        let mut pending = "a界b".to_owned();
        let mut out = Vec::new();
        assert_eq!(flush_wrapped(&mut pending, 3, &mut out).unwrap(), "b");
        assert_eq!(out, "a界\r\n".as_bytes());
    }

    #[test]
    fn input_stops_after_delivering_quit_or_losing_the_receiver() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(forward_line(&tx, "hello".into()));
        assert_eq!(rx.try_recv().unwrap(), "hello");
        assert!(!forward_line(&tx, "/quit".into()));
        assert_eq!(rx.try_recv().unwrap(), "/quit");
        drop(rx);
        assert!(!forward_line(&tx, "detached".into()));
    }

    #[test]
    fn word_jumps_stop_at_the_edges_of_unicode_words() {
        let mut e = Editor::default();
        e.insert("  a界  e\u{301} 👩‍🚀 ");
        for prefix in ["  a界  e\u{301} ", "  a界  ", "  ", "", ""] {
            e.left_word();
            assert_eq!(&e.text[..e.cursor], prefix);
        }
        for prefix in [
            "  a界",
            "  a界  e\u{301}",
            "  a界  e\u{301} 👩‍🚀",
            "  a界  e\u{301} 👩‍🚀 ",
        ] {
            e.right_word();
            assert_eq!(&e.text[..e.cursor], prefix);
        }
        e.right_word();
        assert_eq!(e.cursor, e.text.len());
    }

    #[test]
    fn full_cells_do_not_wrap_or_shift_until_the_next_cluster() {
        let mut e = Editor::default();
        e.insert("e\u{301}界");
        assert_eq!(e.viewport(3), (e.text.clone(), 3));
        assert_eq!(e.viewport(2), ("界".into(), 2));
        let mut pending = "a界".to_owned();
        let mut output = Vec::new();
        assert_eq!(flush_wrapped(&mut pending, 3, &mut output).unwrap(), "a界");
        assert!(output.is_empty());
        assert_eq!(pending, "a界");
        let mut wide = "界".to_owned();
        assert_eq!(flush_wrapped(&mut wide, 1, &mut output).unwrap(), "界");
        assert!(
            output.is_empty(),
            "no blank row before an oversized cluster"
        );
        let mut d = Display {
            size: Some((60, 9)),
            ..Default::default()
        };
        d.draw(&mut output).unwrap();
        assert!(String::from_utf8_lossy(&output).contains("Ctrl+P for the palette"));
        output.clear();
        d.size = Some((60, 8));
        d.draw(&mut output).unwrap();
        assert!(!String::from_utf8_lossy(&output).contains("Type /"));
        d.editor.insert("界abc");
        output.clear();
        assert_eq!(d.draw_prompt(&mut output, 60, true).unwrap(), (5, 7));
        assert!(String::from_utf8_lossy(&output).ends_with("界abc"));
        d.rows = vec![7];
        d.prompt_row = 0;
        output.clear();
        d.clear(&mut output).unwrap();
        assert_eq!(output, b"\r\x1b[2K");
    }

    #[test]
    fn overlays_follow_exact_size_thresholds() {
        let mut d = Display::default();
        d.editor.commands = vec!["/a".into(), "/b".into()];
        d.editor.insert("/");
        assert_eq!(d.editor.hints(8).as_deref(), Some("/a  /b"));
        assert_eq!(d.editor.hints(7).as_deref(), Some("/a …"));
        d.editor.commands = vec!["/alpha".into(), "/beta".into()];
        assert_eq!(d.editor.hints(15).as_deref(), Some("/alpha  /beta"));
        for (cols, height, rows) in [(21, 9, 1), (22, 8, 1), (22, 9, 3), (22, 10, 4)] {
            d.size = Some((cols, height));
            d.draw(&mut Vec::new()).unwrap();
            assert_eq!(d.rows.len(), rows);
        }
        d.editor = Editor::default();
        d.context = "profile".into();
        d.status = "ready".into();
        d.prefs.footer = false;
        assert_eq!(d.status_label(40), "profile");
        d.prefs.footer = true;
        d.prefs.verbose = "off".into();
        assert_eq!(d.status_label(40), "profile");
        d.prefs.verbose = "new".into();
        assert_eq!(d.status_label(40), "profile · ready");
        let width = "☿  profile · ready   / commands  ·  Tab complete  ·  ↑ history".width();
        assert_eq!(d.footer(width - 1), "profile · ready");
        assert!(d.footer(width).contains("Tab complete"));
        assert_eq!(display_width(&d.footer(width)), width);
        assert_eq!(display_width("\x1b[90m界\x1b[0m"), 2);
        for (w, hint) in [
            (22, "/ for commands"),
            (29, "Type / to browse commands"),
            (55, "Ctrl+P for the palette"),
        ] {
            let mut out = Vec::new();
            d.draw_prompt(&mut out, w, true).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains(hint), "{text}");
        }
        let mut out = Vec::new();
        d.draw_prompt(&mut out, 10, true).unwrap();
        assert_eq!(display_width(&String::from_utf8(out).unwrap()), 9);
    }

    #[test]
    fn redraw_clears_only_the_live_rows_and_restores_pending_output() {
        let mut d = Display {
            size: Some((30, 10)),
            active: true,
            context: "ctx".into(),
            ..Default::default()
        };
        let mut out = Vec::new();
        d.draw(&mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("\x1b[2A"));
        d.prefs.statusbar = "top".into();
        d.prefs.compact = true;
        out.clear();
        d.draw(&mut out).unwrap();
        assert_eq!(d.prompt_row, 1);
        d.prefs.statusbar = "off".into();
        d.draw(&mut out).unwrap();
        assert_eq!(d.rows.len(), 1);
        assert!(!String::from_utf8_lossy(&out).contains("\x1b[0A"));
        d.pending = "tail".into();
        d.prompt_row = usize::MAX;
        d.finish(&mut out);
        assert!(out.ends_with(b"tail\r\n"));
        assert!(!d.active);
        assert!(d.rows.is_empty());
        assert!(d.pending.is_empty());
    }

    #[test]
    fn inline_mode_is_opt_in_except_on_dumb_terminals() {
        assert!(!inline_requested(None, None));
        assert!(!inline_requested(Some("0".into()), Some("xterm".into())));
        assert!(inline_requested(None, Some("dumb".into())));
        assert!(inline_requested(Some("1".into()), Some("xterm".into())));
    }

    #[test]
    fn live_input_preserves_the_draft_through_paste_resize_and_notices() {
        // Keep real stdout and process-wide display state private to this test.
        if std::env::var_os("MERCURY_LINE_INPUT_CHILD").is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("live_input_preserves_the_draft_through_paste_resize_and_notices")
                .env("MERCURY_LINE_INPUT_CHILD", "1")
                .arg("--nocapture")
                .env_remove("NO_COLOR")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            let errors = String::from_utf8_lossy(&result.stderr);
            assert!(
                errors.contains("☿  Mercury") && errors.contains("Setup"),
                "{errors}"
            );
            assert!(errors.contains("Mercury v"), "{errors}");
            assert!(!errors.contains("\x1b["), "{errors}");
            let text = String::from_utf8_lossy(&result.stdout);
            assert!(text.contains("test-palette"));
            assert!(text.contains("Show plugins"), "{text}");
            assert!(text.contains("Session: live-session"), "{text}");
            assert!(text.contains("Esc to interrupt"), "{text}");
            assert!(text.contains("--prompt-id fixture --generation 3"));
            assert!(text.contains("\x1b[2J"));
            return;
        }
        crate::banner::print(&crate::banner::Info::default(), "default", None);
        crate::setup::brand("Setup");
        let lock = || display().lock().unwrap();
        lock().size = Some((64, 12));
        lock().active = true;
        let released = KeyEvent {
            kind: KeyEventKind::Release,
            ..key(KeyCode::Char('x'))
        };
        accept(Event::Key(released)).unwrap();
        assert!(lock().editor.text.is_empty());
        assert!(command("/redraw").unwrap());
        draft("d").unwrap();
        assert_eq!(lock().editor.text, "d");
        accept(Event::Key(key(KeyCode::Char('o')))).unwrap();
        assert_eq!(
            accept(Event::Key(key(KeyCode::Enter))).unwrap().as_deref(),
            Some("do")
        );
        for (skin, rgb) in [
            ("light", "125;80;0"),
            ("mint", "100;210;150"),
            ("blue", "100;170;255"),
        ] {
            let mut screen = Display::default();
            screen.prefs.skin = skin.into();
            let mut out = Vec::new();
            screen.draw_prompt(&mut out, 32, false).unwrap();
            assert!(String::from_utf8(out).unwrap().contains(rgb));
        }
        context("model", "profile");
        assert_eq!(lock().context, "profile · model");
        set_commands(vec![SlashCommand {
            name: "/test-palette".into(),
            description: "".into(),
        }])
        .unwrap();
        assert_eq!(lock().editor.commands, ["/test-palette"]);
        assert!(command("/palette").unwrap());
        assert!(lock().editor.text.is_empty());
        status("first").unwrap();
        assert_eq!(lock().status, "first");
        lock().status.clear();
        status("first").unwrap();
        assert!(lock().status.is_empty());
        lock().prefs.verbose = "off".into();
        status("second").unwrap();
        assert!(lock().status.is_empty());
        lock().prefs.verbose = "all".into();
        status("first").unwrap();
        assert_eq!(lock().status, "first");
        accept(Event::Paste("draft".into())).unwrap();
        assert_eq!(lock().editor.text, "draft");
        lock().rows.clear();
        accept(Event::Resize(64, 12)).unwrap();
        assert!(!lock().rows.is_empty());
        write("partial").unwrap();
        crate::cli::display_requests(Vec::new()).unwrap();
        assert_eq!(lock().pending, "partial");
        ensure_line().unwrap();
        assert!(lock().pending.is_empty());
        crate::cli::display_requests(vec![crate::bridge::PendingRequest {
            id: "fixture".into(),
            generation: 3,
            title: "test".into(),
            details: "details".into(),
            kind: crate::bridge::RequestKind::Clarification,
        }])
        .unwrap();
        clear().unwrap();
        assert_eq!(lock().editor.text, "draft");
        lock().editor = Editor::default();
        lock().size = Some((80, 22));
        lock().screen = Some(screen::Screen::new(
            crate::banner::Info::default(),
            "default",
            None,
        ));
        session("live-session");
        busy(true).unwrap();
        busy(false).unwrap();
        set_commands(vec![SlashCommand {
            name: "/plugins".into(),
            description: "Show plugins".into(),
        }])
        .unwrap();
        assert!(command("/palette").unwrap());
        assert_eq!(lock().editor.text, "/");
        assert_eq!(accept(Event::Key(key(KeyCode::Tab))).unwrap(), None);
        assert_eq!(lock().editor.text, "/plugins ");
        drop(Restore);
        assert!(!lock().active);
    }

    #[test]
    fn a_drawn_block_records_every_row_and_its_prompt_index() {
        let mut state = Display {
            size: Some((40, 15)),
            pending: "streamed tail".into(),
            context: "default \u{b7} mock".into(),
            ..Default::default()
        };
        state.active = true;
        state.editor.text = "draft".into();
        let mut out = Vec::new();
        state.draw(&mut out).unwrap();
        assert_eq!(state.rows.len(), 5);
        assert_eq!(state.prompt_row, 2);
        assert!(state.rows[state.prompt_row] <= 40);
    }
}
