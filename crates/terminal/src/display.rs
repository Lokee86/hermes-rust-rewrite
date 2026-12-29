use std::io::{self, Write};

pub(crate) struct Display {
    pub statusbar: String,
    pub footer: bool,
    pub timestamps: bool,
    pub verbose: String,
    pub compact: bool,
    pub skin: String,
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
pub(crate) fn clipboard(text: &str) -> String {
    let Some(payload) = clipboard_payload(text) else {
        return "Reply exceeds the terminal clipboard limit".into();
    };
    match write!(io::stdout(), "\x1b]52;c;{payload}\x07").and_then(|_| io::stdout().flush()) {
        Ok(()) => "Assistant reply sent to terminal clipboard (OSC52)".into(),
        Err(error) => format!("Clipboard request failed: {error}"),
    }
}
fn clipboard_payload(text: &str) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    (text.len() <= 128 * 1024).then(|| STANDARD.encode(text))
}

pub(crate) fn timestamp(seconds: u64) -> String {
    format!("[{:02}:{:02} UTC]", seconds / 3600 % 24, seconds / 60 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_skins_preserves_the_active_theme() {
        let mut display = Display::default();
        display.setting("/skin", "mint");
        let options = display.setting("/skin", "list").unwrap();
        assert_eq!(options, "Available skins: default, light, mint, blue");
        assert_eq!(display.skin, "mint");
    }

    #[test]
    fn display_preferences_and_aliases() {
        let mut prefs = Display::default();
        prefs.setting("/skin", "mint");
        prefs.setting("/footer", "off");
        prefs.setting("/ts", "on");
        prefs.setting("/sb", "off");
        assert_eq!(prefs.skin, "mint");
        assert!(!prefs.footer && prefs.timestamps);
        assert_eq!(prefs.statusbar, "off");
        assert!(prefs.setting("/skin", "invalid").unwrap().contains("Usage"));
        assert_eq!(prefs.skin, "mint");
        assert!(prefs.setting("/model", "").is_none());
    }
    #[test]
    fn display_cycles_preserve_state_on_status_queries() {
        let mut d = Display::default();
        for (name, arg, expected) in [
            ("/footer", "toggle", "footer off"),
            ("/footer", "status", "footer off"),
            ("/footer", "", "footer on"),
            ("/sb", "", "statusbar off"),
            ("/sb", "toggle", "statusbar top"),
            ("/sb", "status", "statusbar top"),
            ("/sb", "bottom", "statusbar bottom"),
            ("/sb", "on", "statusbar top"),
            ("/skin", "status", "skin default"),
            ("/verbose", "cycle", "verbose all"),
            ("/verbose", "status", "verbose all"),
            ("/verbose", "", "verbose verbose"),
            ("/verbose", "", "verbose off"),
            ("/verbose", "new", "verbose new"),
            ("/verbose", "density toggle", "verbose density on"),
        ] {
            assert_eq!(d.setting(name, arg).as_deref(), Some(expected));
        }
    }

    #[test]
    fn clipboard_encoding_and_timestamp_are_exact() {
        assert_eq!(clipboard_payload("hello").unwrap(), "aGVsbG8=");
        let limit = "é".repeat(65536);
        assert!(clipboard_payload(&limit).is_some());
        assert!(clipboard(&(limit + "a")).contains("exceeds"));
        assert_eq!(clipboard_payload("世界").unwrap(), "5LiW55WM");
        assert_eq!(timestamp(3660), "[01:01 UTC]");
    }
}
