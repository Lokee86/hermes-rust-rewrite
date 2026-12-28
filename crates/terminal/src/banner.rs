//! Shared, width-aware startup art. No network, directory scans or model calls.
use std::io::{IsTerminal, stderr};
use unicode_width::UnicodeWidthStr;

const LOGO: [&str; 6] = [
    "███╗   ███╗███████╗██████╗  ██████╗██╗   ██╗██████╗ ██╗   ██╗",
    "████╗ ████║██╔════╝██╔══██╗██╔════╝██║   ██║██╔══██╗╚██╗ ██╔╝",
    "██╔████╔██║█████╗  ██████╔╝██║     ██║   ██║██████╔╝ ╚████╔╝ ",
    "██║╚██╔╝██║██╔══╝  ██╔══██╗██║     ██║   ██║██╔══██╗  ╚██╔╝  ",
    "██║ ╚═╝ ██║███████╗██║  ██║╚██████╗╚██████╔╝██║  ██║   ██║   ",
    "╚═╝     ╚═╝╚══════╝╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚═╝  ╚═╝   ╚═╝   ",
];
// Terminal dot cells sampled from the winged symbol in assets/icon.png.
const MARK9: [&str; 9] = [
    "⠀⠀⠀⠀⠀⠀⢠⠀⠀⠀⠀⡄⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠸⣷⣤⣤⣾⠇⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⢠⣾⠷⠾⣷⡄⠀⠀⠀⠀⠀⠀",
    "⠀⢀⠀⠀⠀⢀⣿⠁⠀⠀⠘⣿⠀⠀⠀⠀⡀⠀",
    "⠀⠈⢻⣿⣿⣿⡇⠀⠀⠀⠀⣿⣿⣿⣿⡟⠁⠀",
    "⠀⠀⠀⠀⠉⠉⣿⡀⠀⠀⢠⡿⠈⠉⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠈⢿⣶⣶⠟⠁⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⢠⣀⣿⡿⠤⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠴⠿⠿⠄⠀⠀⠀⠀⠀⠀⠀",
];
const MARK15: [&str; 15] = [
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⡀⠀⠀⠀⠀⠀⠀⢀⡄⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢸⣧⡀⠀⠀⠀⠀⢀⣼⡇⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠈⢿⣿⣦⣤⣤⣴⣿⡿⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠈⣻⣟⣉⣉⣿⣿⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⣾⣿⠿⠛⠛⠿⣿⣷⡀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣾⡿⠁⠀⠀⠀⠀⠘⣿⣧⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⢳⣤⣀⣀⠀⣀⡀⢸⣿⠃⠀⠀⠀⠀⠀⠀⢸⣿⡄⣀⣀⠀⢀⣀⣤⡞⠀⠀",
    "⠀⠀⠀⠙⣛⣿⣿⣿⣿⣿⣿⠀⠀⠀⠀⠀⠀⠀⢀⣿⣿⣿⣿⣿⣿⣛⠋⠀⠀⠀",
    "⠀⠀⠀⠀⠈⠉⢭⣽⠟⠻⣿⡄⠀⠀⠀⠀⠀⠀⢸⣿⠛⠿⣯⡭⠉⠁⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢿⣷⡀⠀⠀⠀⠀⣠⣿⡏⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠈⢻⣿⣶⣤⣤⣾⣿⠏⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠙⢿⣿⣿⡟⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠠⣀⣀⣸⣿⣿⣶⣦⣄⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠉⠙⣻⣿⣿⡄⠀⠈⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠠⠾⠿⠿⠿⠿⠦⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀",
];
fn fit(text: &str, width: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().filter(|c| !c.is_control()).take(width) {
        out.push(ch);
        if out.width() > width {
            out.pop();
            break;
        }
    }
    out
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Info {
    loaded: bool,
    pub model: String,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    pub total: usize,
}

impl Info {
    pub async fn load(connection: &crate::client::Connection) -> Self {
        let (profile, runtime) = tokio::join!(
            connection
                .client
                .request("profiles.describe", serde_json::json!({})),
            connection
                .client
                .request("setup.runtime_check", serde_json::json!({}))
        );
        let profile = profile.unwrap_or_default();
        let runtime = runtime.unwrap_or_default();
        let mut data = Self {
            loaded: profile["toolsets"].is_array(),
            model: runtime["model"]
                .as_str()
                .or_else(|| profile["model"]["default"].as_str())
                .unwrap_or_default()
                .into(),
            ..Self::default()
        };
        for group in profile["toolsets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|g| g["enabled"] == true)
        {
            let names: Vec<_> = group["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .collect();
            data.total += names.len();
            data.tools.push(format!(
                "{}: {}",
                group["name"].as_str().unwrap_or_default(),
                names.join(", ")
            ));
        }
        data.skills = profile["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["enabled"] == true)
            .filter_map(|s| {
                s["name"]
                    .as_str()
                    .and_then(|name| name.rsplit('/').next())
                    .map(str::to_owned)
            })
            .collect();
        data
    }

    fn panel(&self, profile: &str, session: Option<&str>, n: usize) -> Vec<(usize, String)> {
        let model = if !self.loaded && self.model.is_empty() {
            "Loading profile…"
        } else if self.model.is_empty() {
            "Run mercury setup to configure a model"
        } else {
            self.model.as_str()
        };
        let mut lines = vec![(1, "Available Tools".into())];
        lines.extend(
            self.tools
                .iter()
                .take(n.saturating_sub(7))
                .map(|t| (4, t.clone())),
        );
        if self.tools.is_empty() {
            lines.push((3, "/tools".into()));
        }
        lines.push((1, "Available Skills".into()));
        let skills = if self.skills.is_empty() {
            "/skills".into()
        } else {
            self.skills
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push((4, skills));
        lines.resize(n - 4, (3, String::new()));
        lines.push((1, format!("{model}  ·  Reliquary")));
        lines.push((3, format!("Profile: {profile}")));
        lines.push((
            3,
            format!("Session: {}", session.unwrap_or("New conversation")),
        ));
        lines.push((
            3,
            if self.loaded {
                format!(
                    "{} tools · {} skills · /help for commands",
                    self.total,
                    self.skills.len()
                )
            } else {
                "… tools · … skills · /help for commands".into()
            },
        ));
        lines
    }
}

pub fn rows(
    data: &Info,
    profile: &str,
    session: Option<&str>,
    width: usize,
    height: usize,
) -> Vec<(usize, String)> {
    let title = format!(" Mercury v{} ", env!("CARGO_PKG_VERSION"));
    if width < 48 || height < 10 {
        return vec![
            (0, title),
            (3, format!(" Profile · {profile}")),
            (1, " /help for commands".into()),
        ];
    }
    let w = width.min(110);
    let mut rows = Vec::new();
    if w >= 65 && height >= 18 {
        for (i, row) in LOGO.iter().enumerate() {
            rows.push((i / 2, format!("  {row}")));
        }
        rows.push((3, String::new()));
    }
    let left = (w - title.len() - 2) / 2;
    rows.push((
        1,
        format!(
            "╭{}{}{}╮",
            "─".repeat(left),
            title,
            "─".repeat(w - 2 - title.len() - left)
        ),
    ));
    let wide = w >= 66 && height >= 11;
    let tall = w >= 78 && height >= 24;
    let info = data.panel(profile, session, if tall { 15 } else { 9 });
    for (i, (tone, text)) in info.into_iter().enumerate() {
        if !wide && i == 4 {
            continue;
        }
        let mark = if tall {
            MARK15[i]
        } else if wide {
            MARK9[i]
        } else {
            ""
        };
        let line = fit(&text, w - 6 - mark.width());
        let padding = " ".repeat(w - 6 - mark.width() - line.width());
        rows.push((tone, format!("│  {mark}  {line}{padding}│")));
    }
    rows.push((2, format!("╰{}╯", "─".repeat(w - 2))));
    rows
}
pub fn print(data: &Info, profile: &str, session: Option<&str>) {
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    let color = stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    for (tone, line) in rows(
        data,
        profile,
        session,
        w.saturating_sub(1) as usize,
        h.saturating_sub(4) as usize,
    ) {
        if color {
            let code = [
                "255;215;0",
                "255;191;0",
                "205;127;50",
                "145;145;160",
                "255;248;220",
            ][tone];
            eprintln!("\x1b[38;2;{code}m{line}\x1b[0m");
        } else {
            eprintln!("{line}");
        }
    }
    eprintln!();
}

#[test]
fn banner_fits_narrow_and_wide_windows() {
    for w in 48..130 {
        for h in [10, 11, 17, 18, 30] {
            let lines = rows(&Info::default(), "work", Some(&"界".repeat(80)), w, h);
            assert!(lines.len() <= h);
            for (_, row) in lines {
                assert!(row.width() <= w, "{row}");
            }
        }
    }
}
