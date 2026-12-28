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
const MARK: [&str; 9] = [
    "   ╲         ╱   ",
    "    ╰───┬───╯    ",
    "     ╭──┴──╮     ",
    "    ╱       ╲    ",
    "    ╲       ╱    ",
    "     ╰──┬──╯     ",
    "        │        ",
    "     ───┼───     ",
    "        ╵        ",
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

pub fn rows(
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
    let info = [
        (1, "Session".to_owned()),
        (4, format!("Profile   {profile}")),
        (
            4,
            format!("Chat      {}", session.unwrap_or("New conversation")),
        ),
        (4, "Memory    Reliquary integration".into()),
        (3, String::new()),
        (1, "Commands".into()),
        (4, "/commands   Gateway commands".into()),
        (4, "/new        Start a new conversation".into()),
        (3, "/help for commands".into()),
    ];
    for (i, (tone, text)) in info.into_iter().enumerate() {
        if !wide && i == 4 {
            continue;
        }
        let mark = if wide { MARK[i] } else { "" };
        let line = fit(&text, w - 6 - mark.width());
        let padding = " ".repeat(w - 6 - mark.width() - line.width());
        rows.push((tone, format!("│  {mark}  {line}{padding}│")));
    }
    rows.push((2, format!("╰{}╯", "─".repeat(w - 2))));
    rows
}
pub fn print(profile: &str, session: Option<&str>) {
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    let color = stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    for (tone, line) in rows(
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
                "235;232;220",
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
            let lines = rows("work", Some(&"界".repeat(80)), w, h);
            assert!(lines.len() <= h);
            for (_, row) in lines {
                assert!(row.width() <= w, "{row}");
            }
        }
    }
}
