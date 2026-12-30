//! Shared, width-aware startup art. No network, directory scans or model calls.
mod welcome;
use std::io::{IsTerminal, stderr};
use unicode_width::UnicodeWidthStr;
pub(super) use welcome::Welcome;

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
type Color = (u8, u8, u8);

#[derive(Clone, Debug)]
struct Span {
    content: String,
    color: Option<Color>,
}
impl Span {
    fn raw(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            color: None,
        }
    }
    fn styled(content: impl Into<String>, color: Color) -> Self {
        Self {
            content: content.into(),
            color: Some(color),
        }
    }
}
#[derive(Clone, Debug, Default)]
struct Row {
    spans: Vec<Span>,
}
impl Row {
    fn width(&self) -> usize {
        self.spans.iter().map(|s| s.content.width()).sum()
    }
    fn one(span: Span) -> Self {
        Self { spans: vec![span] }
    }
    fn new(spans: Vec<Span>) -> Self {
        Self { spans }
    }
}
#[cfg(test)]
impl std::fmt::Display for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for span in &self.spans {
            f.write_str(&span.content)?;
        }
        Ok(())
    }
}
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;

const GOLD: Color = (255, 215, 0);
pub(crate) const ACCENT: Color = (255, 191, 0);
const BORDER: Color = (205, 127, 50);
const TEXT: Color = (255, 248, 220);
pub(crate) const MUTED: Color = (168, 164, 152);
type Groups = BTreeMap<String, Vec<String>>;

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Use terminal cells rather than byte offsets. Keep extended clusters intact.
pub fn short(text: &str, width: usize) -> String {
    let text = clean(text);
    if text.width() <= width {
        return text;
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 1;
    let mut result = String::new();
    for g in text.graphemes(true) {
        used += g.width();
        if used > width {
            break;
        }
        result.push_str(g);
    }
    result.push('…');
    result
}

fn packed(items: &[String], width: usize) -> String {
    let all_width =
        items.iter().map(|n| n.width()).sum::<usize>() + 2 * items.len().saturating_sub(1);
    if all_width <= width {
        return items.join(", ");
    }
    let mut names = String::new();
    let mut used = 0;
    for (index, name) in items.iter().enumerate() {
        let left = items.len() - index - 1;
        let reserved = if left == 0 {
            0
        } else {
            format!(", +{left} more").len()
        };
        let next = used + if index == 0 { 0 } else { 2 } + name.width();
        if next + reserved > width {
            if index == 0 {
                if items.len() == 1 {
                    return short(name, width);
                }
                let count = format!("+{} more", items.len());
                return if count.len() <= width {
                    count
                } else {
                    short(&format!("+{}", items.len()), width)
                };
            }
            return format!("{names}, +{} more", items.len() - index);
        }
        if index > 0 {
            names.push_str(", ")
        }
        names.push_str(name);
        used = next;
    }
    names
}

fn label(text: &str, width: usize, color: Color) -> Row {
    Row::one(Span::styled(short(text, width), color))
}
fn center(row: Row, width: usize) -> Row {
    let offset = width.saturating_sub(row.width()) / 2;
    let mut line = Row::one(Span::raw(" ".repeat(offset)));
    line.spans.extend(row.spans);
    line
}
fn fill(row: Row, width: usize) -> Row {
    let gap = width.saturating_sub(row.width());
    let mut row = row;
    row.spans.push(Span::raw(" ".repeat(gap)));
    row
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Info {
    loaded: bool,
    pub model: String,
    pub(super) cwd: String,
    tools: Groups,
    skills: Groups,
    servers: Vec<String>,
}

fn directory() -> String {
    let Ok(cwd) = std::env::current_dir() else {
        return String::new();
    };
    if let Some(home) = std::env::home_dir()
        && let Ok(relative) = cwd.strip_prefix(home)
    {
        return std::path::Path::new("~")
            .join(relative)
            .display()
            .to_string();
    }
    cwd.display().to_string()
}

fn server_names(value: &serde_json::Value) -> Vec<String> {
    value["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let name = clean(row["name"].as_str()?);
            let transport = clean(row["transport"].as_str().unwrap_or("mcp"));
            let status = if row["enabled"] == true {
                "enabled"
            } else {
                "disabled"
            };
            Some(format!("{name} ({transport}) — {status}"))
        })
        .collect()
}

impl Info {
    pub async fn load(connection: &crate::client::Connection) -> Self {
        let (profile, runtime, servers) = tokio::join!(
            connection
                .client
                .request("profiles.describe", serde_json::json!({})),
            connection
                .client
                .request("setup.runtime_check", serde_json::json!({})),
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                connection
                    .client
                    .request("mcp.servers.list", serde_json::json!({}))
            )
        );
        let mut info = Self::read(&profile.unwrap_or_default(), &runtime.unwrap_or_default());
        if let Ok(Ok(value)) = servers {
            info.servers = server_names(&value);
        }
        info
    }

    fn read(profile: &serde_json::Value, runtime: &serde_json::Value) -> Self {
        let mut data = Self {
            loaded: profile["toolsets"].is_array(),
            model: clean(
                runtime["model"]
                    .as_str()
                    .or_else(|| profile["model"]["default"].as_str())
                    .unwrap_or_default(),
            ),
            cwd: clean(&directory()),
            ..Self::default()
        };
        for group in profile["toolsets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|g| g["enabled"] == true)
        {
            let name = clean(
                group["name"]
                    .as_str()
                    .unwrap_or("other")
                    .trim_end_matches("_tools"),
            );
            let names = group["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .map(clean);
            data.tools.entry(name).or_default().extend(names);
        }
        for skill in profile["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["enabled"] == true)
        {
            let Some(path) = skill["name"].as_str() else {
                continue;
            };
            let mut parts = path.rsplit('/');
            let name = parts.next().unwrap_or_default();
            let category = skill["category"]
                .as_str()
                .or_else(|| parts.next())
                .filter(|v| !v.is_empty() && *v != "skills")
                .unwrap_or("other");
            data.skills
                .entry(clean(category))
                .or_default()
                .push(clean(name));
        }
        for names in data.tools.values_mut().chain(data.skills.values_mut()) {
            names.sort()
        }
        data
    }

    fn details(&self, session: Option<&str>, width: usize) -> Vec<Row> {
        let model = match self.model.as_str() {
            "" if !self.loaded => "Loading profile…",
            "" => "Run mercury setup",
            model => model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .trim_end_matches(".gguf"),
        };
        let suffix = " · Reliquary";
        let title = if width >= suffix.width() + 6 {
            format!("{}{suffix}", short(model, width - suffix.width()))
        } else {
            short(model, width)
        };
        let mut rows = vec![if let Some(text) = title.strip_suffix(suffix) {
            Row::new(vec![
                Span::styled(text.to_owned(), ACCENT),
                Span::styled(suffix, (184, 134, 11)),
            ])
        } else {
            label(&title, width, ACCENT)
        }];
        let cwd = if self.cwd.width() > width {
            let last = std::path::Path::new(&self.cwd)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            format!("…/{last}")
        } else {
            self.cwd.clone()
        };
        if !cwd.is_empty() {
            rows.push(label(&cwd, width, MUTED))
        }
        if let Some(id) = session {
            rows.push(label(&format!("Session: {id}"), width, MUTED))
        }
        rows
    }
}

fn members(group: &str, names: &[String], width: usize) -> Row {
    let group = short(group, width.saturating_sub(10));
    let prefix = format!("{group}: ");
    let body = packed(names, width.saturating_sub(prefix.width()));
    Row::new(vec![
        Span::styled(prefix, (184, 134, 11)),
        Span::styled(body, TEXT),
    ])
}

fn group_rows(groups: &Groups, width: usize, limit: usize, loaded: bool, kind: &str) -> Vec<Row> {
    if limit == 0 {
        return Vec::new();
    }
    if groups.is_empty() {
        return vec![label(
            if loaded { "None enabled" } else { "Loading…" },
            width,
            MUTED,
        )];
    }
    let mut shown = limit.min(groups.len());
    if shown < groups.len() {
        shown = shown.saturating_sub(1)
    }
    let mut rows = groups
        .iter()
        .take(shown)
        .map(|(group, names)| members(group, names, width))
        .collect::<Vec<_>>();
    if shown < groups.len() {
        rows.push(label(
            &format!("(and {} more {kind}...)", groups.len() - shown),
            width,
            MUTED,
        ));
    }
    rows
}

fn total(groups: &Groups) -> usize {
    groups.values().map(Vec::len).sum()
}

fn summary(data: &Info, width: usize) -> Row {
    let counts = if data.loaded {
        format!(
            "{} tools · {} skills",
            total(&data.tools),
            total(&data.skills)
        )
    } else {
        "… tools · … skills".into()
    };
    let full = format!("{counts} · /help for commands");
    let text = if full.width() <= width {
        full
    } else if counts.width() + 8 <= width {
        format!("{counts} · /help")
    } else {
        counts
    };
    label(&text, width, MUTED)
}

struct Layout<'a> {
    info: &'a Info,
    profile: &'a str,
    session: Option<&'a str>,
    width: usize,
    height: usize,
}

impl Layout<'_> {
    fn logo(&self) -> Vec<Row> {
        let mut lines = Vec::new();
        let full = self.width >= 94 && self.height >= 21;
        if full {
            for (i, line) in LOGO.iter().enumerate() {
                lines.push(label(
                    &format!("  {line}"),
                    self.width,
                    [GOLD, ACCENT, BORDER][i / 2],
                ));
            }
        }
        if !lines.is_empty() {
            lines.push(Row::default())
        }
        lines
    }

    fn left(&self, width: usize, height: usize) -> Vec<Row> {
        let details = self.info.details(self.session, width);
        let available = height.saturating_sub(details.len() + 1);
        let art: &[&str] = if available >= 15 { &MARK15 } else { &MARK9 };
        let mut lines = Vec::new();
        if height > art.len() + details.len() + 1 {
            lines.push(Row::default())
        }
        for (index, line) in art.iter().enumerate() {
            let color = [GOLD, ACCENT, BORDER][index * 3 / art.len()];
            lines.push(center(label(line, width, color), width));
        }
        lines.push(Row::default());
        lines.extend(details);
        lines
    }

    fn right(&self, width: usize, height: usize, wide: bool) -> Vec<Row> {
        let mut lines = Vec::new();
        if !wide {
            lines.extend(self.info.details(self.session, width));
        }
        let named = self.profile != "default";
        let room = height.saturating_sub(lines.len() + 3 + usize::from(named));
        let tool_count = self.info.tools.len().clamp(1, 9);
        let skill_count = self.info.skills.len().max(1);
        let server_count = self.info.servers.len().min(4).min(room.saturating_sub(9));
        let room = room
            - if server_count > 0 {
                2 + server_count
            } else {
                0
            };
        let gaps = room
            .saturating_sub((tool_count + skill_count).min(9))
            .min(2);
        let space = room - gaps;
        let skills_first = skill_count.min(space / 2).min(3);
        let n_tools = tool_count.min(space - skills_first);
        let n_skills = skill_count.min(space - n_tools);
        lines.push(label("Available Tools", width, ACCENT));
        lines.extend(group_rows(
            &self.info.tools,
            width,
            n_tools,
            self.info.loaded,
            "toolsets",
        ));
        if gaps >= 1 {
            lines.push(Row::default())
        }
        if server_count > 0 {
            lines.push(label("MCP Servers", width, ACCENT));
            for server in self.info.servers.iter().take(server_count) {
                lines.push(label(server, width, MUTED));
            }
            lines.push(Row::default());
        }
        lines.push(label("Available Skills", width, ACCENT));
        lines.extend(group_rows(
            &self.info.skills,
            width.min((self.width * 3 / 5).saturating_sub(10).max(30)),
            n_skills,
            self.info.loaded,
            "categories",
        ));
        if gaps >= 2 {
            lines.push(Row::default())
        }
        if named {
            lines.push(label(&format!("Profile: {}", self.profile), width, ACCENT))
        }
        lines.push(summary(self.info, width));
        lines
    }

    fn render(&self) -> Vec<Row> {
        let w = self.width;
        let h = self.height;
        if w < 32 || h < 10 {
            let mut lines = vec![
                label(&title(), w, GOLD),
                summary(self.info, w),
                label("/help for commands", w, MUTED),
            ];
            lines.truncate(h);
            return lines;
        }
        let mut lines = self.logo();
        let available = h - lines.len() - 2;
        let wide = w >= 70 && available >= 13 + usize::from(self.session.is_some());
        let left_width = if wide { (w * 2 / 5).min(36) } else { 0 };
        let right_width = w - 6 - left_width - if wide { 2 } else { 0 };
        let height = available;
        let left = if wide {
            self.left(left_width, height)
        } else {
            Vec::new()
        };
        let right = self.right(right_width, height, wide);
        lines.push(top(w));
        for index in 0..left.len().max(right.len()) {
            let mut row = Row::default();
            if wide {
                row = fill(left.get(index).cloned().unwrap_or_default(), left_width + 2);
            }
            if let Some(content) = right.get(index) {
                row.spans.extend(content.spans.clone())
            }
            lines.push(panel(row, w));
        }
        lines.push(Row::one(Span::styled(
            format!("╰{}╯", "─".repeat(w - 2)),
            BORDER,
        )));
        lines
    }
}

fn title() -> String {
    format!("Mercury v{}", env!("CARGO_PKG_VERSION"))
}
fn top(width: usize) -> Row {
    let title = format!(" {} ", title());
    let left = (width - 2 - title.width()) / 2;
    let right = width - 2 - left - title.width();
    Row::new(vec![
        Span::styled(format!("╭{}", "─".repeat(left)), BORDER),
        Span::styled(title, GOLD),
        Span::styled(format!("{}╮", "─".repeat(right)), BORDER),
    ])
}
fn panel(content: Row, width: usize) -> Row {
    let mut line = Row::one(Span::styled("│  ", BORDER));
    line.spans.extend(fill(content, width - 6).spans);
    line.spans.push(Span::styled("  │", BORDER));
    line
}

fn startup_rows(info: &Info, profile: &str, session: Option<&str>, w: u16, h: u16) -> Vec<Row> {
    let welcome = h >= 24 && w >= 38;
    let tip = h >= 32 && w >= 62;
    let reserved = 6 + u16::from(welcome) + 2 * u16::from(tip);
    let layout = Layout {
        info,
        profile,
        session,
        width: w.saturating_sub(1) as usize,
        height: h.saturating_sub(reserved) as usize,
    };
    let mut rows = if info.loaded {
        layout.render()
    } else {
        vec![
            label(&title(), layout.width, GOLD),
            label("Type /model or /help for details.", layout.width, MUTED),
        ]
    };
    if welcome {
        rows.push(Row::default());
        let greeting = if w >= 60 {
            "Welcome to Mercury! Type your message or /help for commands."
        } else {
            "Welcome to Mercury! Try /help."
        };
        rows.push(label(greeting, layout.width, TEXT));
        if tip {
            rows.push(label(
                "✦ Tip: Type /model to see the active model for this chat.",
                layout.width,
                (184, 134, 11),
            ));
        }
    }
    rows
}

pub fn print(info: &Info, profile: &str, session: Option<&str>) {
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    let color = stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    eprintln!(
        "{}",
        render_rows(startup_rows(info, profile, session, w, h), color)
    );
}

fn render_rows(rows: Vec<Row>, color: bool) -> String {
    let mut output = String::new();
    for row in rows {
        for span in row.spans {
            if color && let Some((r, g, b)) = span.color {
                let weight = if span.content.starts_with("Available ")
                    || span.content == "MCP Servers"
                    || span.content.starts_with(" Mercury v")
                {
                    "1;"
                } else {
                    ""
                };
                output.push_str(&format!(
                    "\x1b[{weight}38;2;{r};{g};{b}m{}\x1b[0m",
                    span.content
                ))
            } else {
                output.push_str(&span.content)
            }
        }
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn packed_counts_and_unicode_labels_fit_exact_cell_boundaries() {
        assert_eq!(short("界", 0), "");
        assert_eq!(short("界", 1), "…");
        assert_eq!(short("界", 2), "界");
        assert_eq!(short("a\nb\rc", 3), "abc");
        assert_eq!(packed(&[], 0), "");
        let names = ["one".into(), "two".into(), "a long name".into()];
        assert_eq!(packed(&names, 2), "+3");
        assert_eq!(packed(&names, 7), "+3 more");
        assert_eq!(packed(&names, 11), "+3 more");
        assert_eq!(packed(&names, 12), "one, +2 more");
        assert_eq!(packed(&names, 17), "one, two, +1 more");
        assert_eq!(packed(&names, 21), "one, two, a long name");
        assert_eq!(packed(&names[2..], 3), "a …");
    }

    #[test]
    fn counts_include_only_named_enabled_groups_and_pack_at_exact_width() {
        let data = Info::read(
            &json!({"skills":[
                {"enabled":true,"name":"skills/first"},
                {"enabled":true,"name":"second","category":""},
                {"enabled":true,"name":"web/last"}
            ]}),
            &json!({}),
        );
        assert_eq!(data.cwd, directory());
        assert!(!data.cwd.is_empty());
        let path = std::env::current_dir().unwrap();
        assert!(data.cwd == "~" || path.file_name() == std::path::Path::new(&data.cwd).file_name());
        assert!(Info::read(&json!({"toolsets":[]}), &json!({})).loaded);
        assert_eq!(data.skills["other"], ["first", "second"]);
        assert_eq!(total(&data.skills), 3);
        let rows = group_rows(&data.skills, 40, 1, true, "categories");
        assert_eq!(rows[0].to_string(), "(and 2 more categories...)");
        assert_eq!(packed(&vec!["a".into(); 4], 9), "+4 more");
        assert_eq!(packed(&vec!["a".into(); 10], 13), "a, a, +8 more");
        assert_eq!(packed(&vec!["a".into(); 10], 10), "a, +9 more");
    }

    #[test]
    fn narrow_headers_keep_the_version_and_shorten_only_overflowing_paths() {
        let data = Info {
            model: "model".into(),
            cwd: "workspace/project".into(),
            ..Default::default()
        };
        assert_eq!(data.details(None, 17)[1].to_string(), "workspace/project");
        assert_eq!(data.details(None, 16)[1].to_string(), "…/project");
        assert_eq!(data.details(None, 10)[0].to_string(), "model");
        let layout = Layout {
            info: &data,
            profile: "default",
            session: None,
            width: 32,
            height: 10,
        };
        let rows = layout.render();
        assert_eq!(
            rows[0].spans[1].content,
            format!(" Mercury v{} ", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(rows[0].width(), 32);
        let left = rows[0].spans[0].content.width();
        let right = rows[0].spans[2].content.width();
        assert!(left <= right && right - left <= 1);
        assert!(rows[0].spans[0].content.starts_with("╭──"));
        assert!(layout.logo().is_empty());
    }

    #[test]
    fn logo_colors_and_section_weights_are_preserved() {
        let info = Info::default();
        let layout = Layout {
            info: &info,
            profile: "default",
            session: None,
            width: 94,
            height: 21,
        };
        let logo = layout.logo();
        assert_eq!(logo.len(), 7);
        assert_eq!(logo[1].spans[0].color, Some(GOLD));
        assert_eq!(logo[4].spans[0].color, Some(BORDER));
        let mark = layout.left(32, 17);
        assert_eq!(mark[5].spans[1].color, Some(ACCENT));
        let rows = vec![
            label("MCP Servers", 20, (1, 2, 3)),
            label("entry", 20, (1, 2, 3)),
        ];
        assert_eq!(render_rows(rows.clone(), false), "MCP Servers\nentry\n");
        assert_eq!(
            render_rows(rows, true),
            "\x1b[1;38;2;1;2;3mMCP Servers\x1b[0m\n\x1b[38;2;1;2;3mentry\x1b[0m\n"
        );
    }

    #[test]
    fn names_are_whole_and_the_remainder_is_counted() {
        let names = vec!["apple".to_owned(), "browser".into(), "report".into()];
        assert_eq!(packed(&names, 14), "apple, +2 more");
        assert_eq!(packed(&names, 22), "apple, browser, report");
        assert_eq!(short("a👩‍💻abc", 4), "a👩‍💻…");
        assert_eq!(short("a\u{301}bc", 2), "a\u{301}…");
    }

    #[test]
    fn profile_names_are_grouped_sorted_and_sanitized() {
        let info = Info::read(
            &json!({
                "toolsets":[{"enabled":true,"name":"file_tools","tools":["write","read"]}],
                "skills":[{"enabled":true,"name":"upstream/skills/apple/notes"},{"enabled":true,"name":"apple/calendar"},{"enabled":false,"name":"private"}]
            }),
            &json!({"model":"abc\u{1b}def"}),
        );
        assert_eq!(info.skills["apple"], ["calendar", "notes"]);
        assert_eq!(info.tools["file"], ["read", "write"]);
        assert_eq!(info.model, "abcdef");
    }

    #[test]
    fn profile_details_distinguish_loading_from_setup_and_keep_the_directory() {
        let mut info = Info::default();
        let loading = info.details(None, 40);
        assert_eq!(loading.len(), 1);
        assert_eq!(loading[0].to_string(), "Loading profile… · Reliquary");
        info.loaded = true;
        info.cwd = "project".into();
        let ready = info.details(Some("chat"), 40);
        assert_eq!(ready[0].to_string(), "Run mercury setup · Reliquary");
        assert_eq!(ready[1].to_string(), "project");
        assert_eq!(ready[2].to_string(), "Session: chat");

        let exact = " · Reliquary".width() + 6;
        assert!(
            info.details(None, exact)[0]
                .to_string()
                .ends_with("Reliquary")
        );
        let counts = "0 tools · 0 skills";
        let with_help = format!("{counts} · /help");
        assert_eq!(summary(&info, with_help.width() - 1).to_string(), counts);
        assert_eq!(summary(&info, with_help.width()).to_string(), with_help);
    }

    #[test]
    fn a_tight_panel_reserves_a_profile_row_and_shares_space_with_skills() {
        let mut info = Info {
            loaded: true,
            ..Default::default()
        };
        for index in 0..6 {
            info.tools
                .insert(format!("tool{index}"), vec!["run".into()]);
            info.skills
                .insert(format!("skill{index}"), vec!["read".into()]);
        }
        let layout = Layout {
            info: &info,
            profile: "work",
            session: None,
            width: 80,
            height: 14,
        };
        let labels = |rows: Vec<Row>| {
            rows.into_iter()
                .map(|row| row.to_string())
                .collect::<Vec<_>>()
        };
        // Four rows remain after the two headings, profile and summary.
        let named = labels(layout.right(40, 8, true));
        assert_eq!(named.len(), 8);
        assert_eq!(named[1], "tool0: run");
        assert_eq!(named[2], "(and 5 more toolsets...)");
        assert_eq!(named[4], "skill0: read");
        assert_eq!(named[5], "(and 5 more categories...)");
        assert_eq!(named[6], "Profile: work");

        let default = Layout {
            profile: "default",
            ..layout
        };
        let rows = labels(default.right(40, 8, true));
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[2], "tool1: run");
        assert!(!rows.iter().any(|line| line.starts_with("Profile:")));
    }

    #[test]
    fn an_exact_fit_keeps_all_categories_before_inserting_blank_rows() {
        let info = Info {
            loaded: true,
            tools: Groups::from([
                ("first".into(), vec!["a".into()]),
                ("second".into(), vec!["b".into()]),
            ]),
            skills: Groups::from([("last".into(), vec!["c".into()])]),
            ..Default::default()
        };
        let panel = Layout {
            info: &info,
            profile: "default",
            session: None,
            width: 80,
            height: 16,
        };
        let rows = panel.right(40, 6, true);
        assert_eq!(rows[2].to_string(), "second: b");
        assert_eq!(rows[4].to_string(), "last: c");
    }

    #[test]
    fn wide_panel_requires_room_for_the_session_row() {
        let info = Info {
            loaded: true,
            cwd: "project".into(),
            ..Default::default()
        };
        let has_mark = |height, session| {
            Layout {
                info: &info,
                profile: "default",
                session,
                width: 70,
                height,
            }
            .render()
            .iter()
            .any(|row| row.to_string().contains(MARK9[0]))
        };
        assert!(!has_mark(14, None));
        assert!(has_mark(15, None));
        assert!(!has_mark(15, Some("chat")));
        assert!(has_mark(16, Some("chat")));
    }

    #[test]
    fn wide_banner_centers_the_mark_and_leaves_a_gutter_before_tools() {
        let info = Info::default();
        let layout = Layout {
            info: &info,
            profile: "default",
            session: None,
            width: 80,
            height: 16,
        };
        let rows = layout.render();
        // Three border cells, a 32-cell left panel and a two-cell gutter.
        assert!(
            rows[1]
                .to_string()
                .starts_with(&format!("│{}Available Tools", " ".repeat(36)))
        );
        let centered = format!("{:^32}", MARK9[0]);
        assert!(rows[2].to_string().starts_with(&format!("│  {centered}")));
        assert!(
            !layout.right(40, 16, true)[0]
                .to_string()
                .contains("Loading profile")
        );
        assert!(
            layout.right(40, 16, false)[0]
                .to_string()
                .contains("Loading profile")
        );
        let compact = layout.left(32, 11);
        assert_eq!(compact[0].to_string().trim_start(), MARK9[0]);
    }

    #[test]
    fn startup_reserves_room_for_the_greeting_and_tip_only_when_they_fit() {
        let mut info = Info {
            loaded: true,
            ..Default::default()
        };
        for i in 0..30 {
            info.skills.insert(format!("group{i}"), vec!["read".into()]);
        }
        let rows = |w, h| startup_rows(&info, "default", None, w, h);
        let last = |w, h| rows(w, h).last().unwrap().to_string();
        assert!(!last(37, 24).contains("Welcome"));
        assert!(!last(38, 23).contains("Welcome"));
        assert_eq!(last(38, 24), "Welcome to Mercury! Try /help.");
        assert!(last(61, 32).starts_with("Welcome to Mercury! Type"));
        assert!(last(62, 31).starts_with("Welcome to Mercury! Type"));
        assert_eq!(rows(62, 24).len(), 19);
        let tall = rows(62, 32);
        assert!(tall.last().unwrap().to_string().starts_with("✦ Tip:"));
        assert_eq!(tall.len(), 26);
    }

    #[test]
    fn tall_windows_show_every_skill_category_and_only_public_server_fields() {
        let mut info = Info {
            loaded: true,
            servers: server_names(
                &json!({"servers":[{"name":"local","transport":"http","enabled":false,"env":["secret"]}]}),
            ),
            ..Default::default()
        };
        for n in 0..21 {
            info.skills
                .insert(format!("skill{n:02}"), vec!["example".into(); 30]);
        }
        let rows = Layout {
            info: &info,
            profile: "default",
            session: None,

            width: 206,
            height: 48,
        }
        .render();
        let text = rows.iter().map(ToString::to_string).collect::<String>();
        assert!(text.contains("local (http) — disabled"));
        assert!(!text.contains("secret"));
        assert!(text.contains("skill20: example"));
        assert!(text.contains("+20 more"));
        assert!(!text.contains("more categories"));
    }

    #[test]
    fn banner_respects_cell_and_row_budgets() {
        let mut info = Info {
            loaded: true,
            servers: vec!["test".into(); 8],
            model: "provider/模型".repeat(10),
            cwd: "/dir/very-long-directory-name/界".repeat(4),
            ..Default::default()
        };
        for n in 0..13 {
            let names = vec![
                "a\u{301}中文".repeat(3),
                "👩‍💻".repeat(50),
                "stream".to_owned(),
            ];
            info.tools.insert(format!("tools{n}"), names.clone());
            info.skills.insert(format!("skills{n}"), names);
        }
        for width in [
            1, 11, 29, 32, 36, 52, 64, 70, 80, 89, 90, 94, 95, 106, 160, 210,
        ] {
            for height in 1..=38 {
                let layout = Layout {
                    info: &info,
                    profile: "work",
                    session: Some("session-id-that-is-quite-long-123456789"),
                    width,
                    height,
                };
                let rows = layout.render();
                assert!(rows.len() <= height, "{width} x {height} ");
                for row in rows {
                    assert!(row.width() <= width, "{width} x {height} {row:?}");
                    if row.to_string().starts_with('│') {
                        assert_eq!(row.width(), width);
                    }
                }
            }
        }
    }
}
