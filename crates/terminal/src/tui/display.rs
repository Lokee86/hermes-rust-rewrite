use super::model::{App, Message, now_secs};
use ratatui::{buffer::Buffer, style::Color};
use std::io::{self, Write};

pub(crate) struct Display {
    pub statusbar: String,
    pub footer: bool,
    pub timestamps: bool,
    pub verbose: String,
    pub compact: bool,
    pub skin: String,
    pub redraw: bool,
}
impl Default for Display {
    fn default() -> Self {
        Self {
            statusbar: "bottom".into(),
            footer: true,
            timestamps: false,
            verbose: "new".into(),
            compact: false,
            skin: "default".into(),
            redraw: false,
        }
    }
}
impl Display {
    pub(crate) fn setting(&mut self, name: &str, arg: &str) -> Option<String> {
        Some(match name {
            "/footer" => toggle(&mut self.footer, arg, "footer"),
            "/timestamps" | "/ts" => toggle(&mut self.timestamps, arg, "timestamps (UTC)"),
            "/statusbar" | "/sb" => statusbar(self, arg),
            "/skin" => skin(self, arg),
            "/verbose" => verbose(self, arg),
            _ => return None,
        })
    }
    pub fn apply(&self, buffer: &mut Buffer) {
        if self.skin == "default" {
            return;
        }
        for cell in &mut buffer.content {
            if cell.fg == super::view::GOLD {
                cell.fg = self.accent();
            }
            if self.skin == "light" {
                if cell.bg == super::view::PANEL || cell.bg == Color::Rgb(16, 16, 20) {
                    cell.bg = Color::Rgb(248, 248, 248);
                }
                if cell.fg == crate::banner::ACCENT {
                    cell.fg = self.accent();
                }
                if cell.fg == super::view::INK {
                    cell.fg = Color::Rgb(25, 25, 30);
                }
                if cell.fg == super::view::MUTED || cell.fg == crate::banner::MUTED {
                    cell.fg = Color::Rgb(80, 80, 90);
                }
            }
        }
    }
    fn accent(&self) -> Color {
        match self.skin.as_str() {
            "light" => Color::Rgb(125, 80, 0),
            "mint" => Color::Rgb(100, 210, 150),
            "blue" => Color::Rgb(100, 170, 255),
            _ => super::view::GOLD,
        }
    }
}

pub(super) fn command(app: &mut App, text: &str) -> bool {
    let (name, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let arg = arg.trim().to_lowercase();
    let notice = match name {
        "/redraw" => {
            app.display.redraw = true;
            "Display redrawn".into()
        }
        "/palette" => {
            app.editor.clear();
            app.editor.insert("/");
            app.completion.reopen();
            return true;
        }
        "/copy" => copy(app, &arg),
        _ => match app.display.setting(name, &arg) {
            Some(result) => result,
            None => return false,
        },
    };
    app.prompt_history.record(text);
    app.editor.clear();
    app.notice(notice);
    true
}
fn toggle(value: &mut bool, arg: &str, label: &str) -> String {
    match arg {
        "" | "toggle" => *value = !*value,
        "on" => *value = true,
        "off" => *value = false,
        "status" => {}
        _ => {
            return format!(
                "Usage: /{} [on|off|toggle|status]",
                label.split_whitespace().next().unwrap_or(label)
            );
        }
    }
    format!("{label} {}", if *value { "on" } else { "off" })
}
fn statusbar(display: &mut Display, arg: &str) -> String {
    let next = match arg {
        "" | "toggle" if display.statusbar == "off" => "top",
        "" | "toggle" => "off",
        "on" | "top" => "top",
        "off" | "bottom" => arg,
        "status" => return format!("statusbar {}", display.statusbar),
        _ => return "Usage: /statusbar [on|off|top|bottom|status]".into(),
    };
    display.statusbar = next.into();
    format!("statusbar {next}")
}
fn skin(display: &mut Display, arg: &str) -> String {
    match arg {
        "" | "status" => return format!("skin {}", display.skin),
        "list" => return "Available skins: default, light, mint, blue".into(),
        "default" | "light" | "mint" | "blue" => display.skin = arg.into(),
        _ => return "Usage: /skin [default|light|mint|blue|list|status]".into(),
    }
    format!("skin {arg}")
}
fn verbose(display: &mut Display, arg: &str) -> String {
    if let Some(mode) = arg.strip_prefix("density") {
        return toggle(&mut display.compact, mode.trim(), "verbose density");
    }
    let modes = ["off", "new", "all", "verbose"];
    if arg.is_empty() || arg == "cycle" {
        let index = modes
            .iter()
            .position(|mode| *mode == display.verbose)
            .unwrap_or(0);
        display.verbose = modes[(index + 1) % modes.len()].into();
    } else if modes.contains(&arg) {
        display.verbose = arg.into();
    } else if arg != "status" {
        return "Usage: /verbose [off|new|all|verbose|cycle|status] or /verbose density [on|off]"
            .into();
    }
    format!("verbose {}", display.verbose)
}
fn copy(app: &App, arg: &str) -> String {
    let messages: Vec<_> = app
        .messages
        .iter()
        .filter(|message| {
            !message.user && !message.failed && !message.notice && !message.text.is_empty()
        })
        .collect();
    let index = if arg.is_empty() {
        messages.len().checked_sub(1)
    } else {
        arg.parse::<usize>()
            .ok()
            .and_then(|index| index.checked_sub(1))
    };
    let Some(message) = index.and_then(|index| messages.get(index)) else {
        return "Usage: /copy [1-based assistant message number]; no matching reply".into();
    };
    clipboard(&message.text)
}

pub(crate) fn clipboard(text: &str) -> String {
    if text.len() > 128 * 1024 {
        return "Reply exceeds the terminal clipboard limit".into();
    }
    let payload = base64(text.as_bytes());
    match write!(io::stdout(), "\x1b]52;c;{payload}\x07").and_then(|_| io::stdout().flush()) {
        Ok(()) => "Assistant reply sent to terminal clipboard (OSC52)".into(),
        Err(error) => format!("Clipboard request failed: {error}"),
    }
}
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
    for chunk in bytes.chunks(3) {
        let value = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        output.push(DIGITS[((value >> 18) & 63) as usize] as char);
        output.push(DIGITS[((value >> 12) & 63) as usize] as char);
        output.push(if chunk.len() > 1 {
            DIGITS[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            DIGITS[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    output
}
pub(crate) fn timestamp(seconds: u64) -> String {
    format!("[{:02}:{:02} UTC]", seconds / 3600 % 24, seconds / 60 % 60)
}
impl App {
    pub fn notice(&mut self, text: String) {
        self.status = text.clone();
        self.messages.push(Message {
            user: false,
            text,
            failed: false,
            created: now_secs(),
            notice: true,
        });
        self.follow = true;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_display_commands_change_actual_state() {
        let mut app = App::new("default", None);
        for command_text in [
            "/footer off",
            "/statusbar top",
            "/timestamps on",
            "/verbose density on",
            "/skin light",
            "/redraw",
        ] {
            assert!(command(&mut app, command_text));
        }
        assert!(!app.display.footer);
        assert_eq!(app.display.statusbar, "top");
        assert!(app.display.timestamps);
        assert!(app.display.compact);
        assert_eq!(app.display.skin, "light");
        assert!(app.display.redraw);
    }
    #[test]
    fn invalid_arguments_leave_preferences_unchanged() {
        let mut app = App::new("default", None);
        command(&mut app, "/skin nonexistent");
        command(&mut app, "/footer banana");
        assert_eq!(app.display.skin, "default");
        assert!(app.display.footer);
        assert!(app.status.contains("Usage:"));
    }
    #[test]
    fn palette_opens_completions_and_unknown_commands_are_forwardable() {
        let mut app = App::new("default", None);
        assert!(command(&mut app, "/palette"));
        assert_eq!(app.editor.text, "/");
        assert!(!app.completion.candidates("/").is_empty());
        assert!(!command(&mut app, "/model"));
    }
    #[test]
    fn clipboard_encoding_and_timestamp_are_exact() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64("世界".as_bytes()), "5LiW55WM");
        assert_eq!(timestamp(3660), "[01:01 UTC]");
    }
}
