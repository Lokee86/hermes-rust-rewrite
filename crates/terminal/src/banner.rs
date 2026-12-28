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
use ratatui::{
    style::Color,
    text::{Line, Span},
};
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;

const GOLD: Color = Color::Rgb(255, 215, 0);
pub(crate) const ACCENT: Color = Color::Rgb(255, 191, 0);
const BORDER: Color = Color::Rgb(205, 127, 50);
const TEXT: Color = Color::Rgb(255, 248, 220);
pub(crate) const MUTED: Color = Color::Rgb(168, 164, 152);
type Groups = BTreeMap<String, Vec<String>>;
type Row = Line<'static>;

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
    Line::from(Span::styled(short(text, width), color))
}
fn center(row: Row, width: usize) -> Row {
    let offset = width.saturating_sub(row.width()) / 2;
    let mut line = Line::raw(" ".repeat(offset));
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
    cwd: String,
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
            cwd: directory(),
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
            Line::from(vec![
                Span::styled(text.to_owned(), ACCENT),
                Span::styled(suffix, Color::Rgb(184, 134, 11)),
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

#[derive(Clone, Copy, Default)]
pub struct Sections {
    pub tools_closed: bool,
    pub skills_open: bool,
    pub tools_row: Option<u16>,
    pub skills_row: Option<u16>,
}
impl Sections {
    pub fn toggle_at(&mut self, row: u16) {
        if self.tools_row == Some(row) {
            self.tools_closed = !self.tools_closed
        }
        if self.skills_row == Some(row) {
            self.skills_open = !self.skills_open
        }
    }
}

fn members(group: &str, names: &[String], width: usize) -> Row {
    let group = short(group, width.saturating_sub(10));
    let prefix = format!("{group}: ");
    let body = packed(names, width.saturating_sub(prefix.width()));
    Line::from(vec![
        Span::styled(prefix, Color::Rgb(184, 134, 11)),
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

fn heading(name: &str, groups: &Groups, open: bool, tui: bool, width: usize) -> Row {
    let text = if !tui {
        format!("Available {name}")
    } else if open {
        format!("▾ Available {name}")
    } else {
        let count = total(groups);
        let full = format!(
            "▸ Available {name} ({count} in {} categories)",
            groups.len()
        );
        if full.width() <= width && name == "Skills" && groups.len() > 1 {
            full
        } else {
            format!("▸ Available {name} ({count})")
        }
    };
    label(&text, width, ACCENT)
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
    tui: bool,
    width: usize,
    height: usize,
}

impl Layout<'_> {
    fn logo(&self) -> Vec<Row> {
        let mut lines = Vec::new();
        let full = self.width >= (if self.tui { LOGO[0].width() + 2 } else { 94 })
            && self.height >= if self.tui { 22 } else { 21 };
        if full {
            for (i, line) in LOGO.iter().enumerate() {
                lines.push(label(
                    &format!("  {line}"),
                    self.width,
                    [GOLD, ACCENT, BORDER][i / 2],
                ));
            }
        }
        if self.tui && self.width >= 34 && self.height >= 16 {
            if !full {
                lines.push(label("☿ Mercury", self.width, GOLD))
            }
            lines.push(label("☿ Messenger of the Digital Gods", self.width, MUTED));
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

    fn right(
        &self,
        width: usize,
        height: usize,
        wide: bool,
        sections: &mut Sections,
        offset: usize,
    ) -> Vec<Row> {
        let mut lines = Vec::new();
        if wide && self.tui {
            lines.push(center(label(&title(), width, GOLD), width));
        }
        if !wide {
            lines.extend(self.info.details(self.session, width));
        }
        let named = self.profile != "default";
        let room = height.saturating_sub(lines.len() + 3 + usize::from(named));
        let tools = !self.tui || !sections.tools_closed;
        let skills = !self.tui || sections.skills_open;
        let tool_count = if tools {
            self.info.tools.len().clamp(1, 9)
        } else {
            0
        };
        let skill_count = if skills {
            self.info.skills.len().max(1)
        } else {
            0
        };
        let server_count = self.info.servers.len().min(4).min(room.saturating_sub(9));
        let room = room
            - if server_count > 0 {
                2 + server_count
            } else {
                0
            };
        let gaps = room
            .saturating_sub((tool_count + skill_count).min(9))
            .min(if self.tui { 3 } else { 2 });
        let space = room - gaps;
        let skills_first = if skills {
            skill_count.min(space / 2).min(3)
        } else {
            0
        };
        let n_tools = tool_count.min(space - skills_first);
        let n_skills = skill_count.min(space - n_tools);
        if gaps >= 3 {
            lines.push(Row::default())
        }
        sections.tools_row = Some((offset + lines.len()) as u16);
        lines.push(heading("Tools", &self.info.tools, tools, self.tui, width));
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
        sections.skills_row = Some((offset + lines.len()) as u16);
        lines.push(heading(
            "Skills",
            &self.info.skills,
            skills,
            self.tui,
            width,
        ));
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

    fn render(&self, sections: &mut Sections) -> Vec<Row> {
        sections.tools_row = None;
        sections.skills_row = None;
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
        let wide = w >= (if self.tui { 90 } else { 70 })
            && available >= 13 + usize::from(self.session.is_some());
        let left_width = if wide { (w * 2 / 5).min(36) } else { 0 };
        let right_width = w - 6 - left_width - if wide { 2 } else { 0 };
        let pad = usize::from(self.tui && available >= 16);
        let height = available - 2 * pad;
        let left = if wide {
            self.left(left_width, height)
        } else {
            Vec::new()
        };
        let right = self.right(right_width, height, wide, sections, lines.len() + 1 + pad);
        lines.push(top(w, !wide || !self.tui));
        if pad > 0 {
            lines.push(panel(Row::default(), w))
        }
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
        if pad > 0 {
            lines.push(panel(Row::default(), w))
        }
        lines.push(Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(w - 2)),
            BORDER,
        )));
        lines
    }
}

fn title() -> String {
    format!("Mercury v{}", env!("CARGO_PKG_VERSION"))
}
fn top(width: usize, titled: bool) -> Row {
    let title = if titled {
        format!(" {} ", title())
    } else {
        String::new()
    };
    let left = (width - 2 - title.width()) / 2;
    let right = width - 2 - left - title.width();
    Line::from(vec![
        Span::styled(format!("╭{}", "─".repeat(left)), BORDER),
        Span::styled(title, GOLD),
        Span::styled(format!("{}╮", "─".repeat(right)), BORDER),
    ])
}
fn panel(content: Row, width: usize) -> Row {
    let mut line = Line::from(Span::styled("│  ", BORDER));
    line.spans.extend(fill(content, width - 6).spans);
    line.spans.push(Span::styled("  │", BORDER));
    line
}

pub fn screen(
    info: &Info,
    profile: &str,
    session: Option<&str>,
    width: usize,
    height: usize,
    sections: &mut Sections,
) -> Vec<Row> {
    Layout {
        info,
        profile,
        session,
        width,
        height,
        tui: true,
    }
    .render(sections)
}

pub fn print(info: &Info, profile: &str, session: Option<&str>) {
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    let color = stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let welcome = h >= 24 && w >= 38;
    let tip = h >= 32 && w >= 62;
    let reserved = 6 + u16::from(welcome) + 2 * u16::from(tip);
    let layout = Layout {
        info,
        profile,
        session,
        width: w.saturating_sub(1) as usize,
        height: h.saturating_sub(reserved) as usize,
        tui: false,
    };
    let mut output = String::new();
    let mut rows = if info.loaded {
        layout.render(&mut Sections::default())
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
                Color::Rgb(184, 134, 11),
            ));
        }
    }
    for row in rows {
        for span in row.spans {
            if color && let Some(Color::Rgb(r, g, b)) = span.style.fg {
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
    eprintln!("{output}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            tui: false,
            width: 206,
            height: 48,
        }
        .render(&mut Sections::default());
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
                for tui in [false, true] {
                    let layout = Layout {
                        info: &info,
                        profile: "work",
                        session: Some("session-id-that-is-quite-long-123456789"),
                        tui,
                        width,
                        height,
                    };
                    let rows = layout.render(&mut Sections {
                        skills_open: true,
                        ..Default::default()
                    });
                    assert!(rows.len() <= height, "{width} x {height} tui={tui}");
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
}
