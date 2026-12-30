//! Responsive session card adapted from the upstream Ink branding component.
//! See LICENSE-UPSTREAM-AGENT. All counts come from the attached profile.
use super::*;

pub(crate) struct Welcome {
    pub info: Info,
    pub profile: String,
    pub session: Option<String>,
    pub expanded: [bool; 3],
}

impl Welcome {
    pub fn rows(&self, w: usize, h: usize) -> Vec<String> {
        if w < 28 || h < 9 {
            return vec![short(&title(), w), short("/help for commands", w)];
        }
        let mut rows = Vec::new();
        if w >= LOGO[0].width() + 2 && h >= 19 {
            for (index, line) in LOGO.iter().enumerate() {
                rows.push(label(
                    &format!(" {line}"),
                    w,
                    [GOLD, ACCENT, BORDER][index / 2],
                ));
            }
            rows.push(label(" ☿ Mercury · Native agent terminal", w, MUTED));
            if h >= 24 {
                rows.push(Row::default());
            }
        }
        let body = h.saturating_sub(rows.len() + 2);
        let wide = w >= 76 && body >= 12;
        let left_width = if wide { (w * 2 / 5).min(36) } else { 0 };
        let room = w - 6 - left_width - if wide { 2 } else { 0 };
        let layout = Layout {
            info: &self.info,
            profile: &self.profile,
            session: self.session.as_deref(),
            width: w,
            height: h,
        };
        let left = if wide {
            layout.left(left_width, body.min(20))
        } else {
            vec![]
        };
        let right = self.sections(room, body, wide);
        rows.push(top(w));
        for i in 0..left.len().max(right.len()) {
            let mut row = Row::default();
            if wide {
                row = fill(left.get(i).cloned().unwrap_or_default(), left_width + 2);
            }
            if let Some(value) = right.get(i) {
                row.spans.extend(value.spans.clone())
            }
            rows.push(panel(row, w));
        }
        rows.push(label(&format!("╰{}╯", "─".repeat(w - 2)), w, BORDER));
        if rows.len() + 2 <= h {
            rows.push(Row::default());
            rows.push(label(
                "☿ Welcome to Mercury! Type your message or /help for commands.",
                w,
                TEXT,
            ));
        }
        render_rows(rows, std::env::var_os("NO_COLOR").is_none())
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn sections(&self, width: usize, height: usize, wide: bool) -> Vec<Row> {
        let mut rows = if wide {
            vec![Row::default()]
        } else {
            self.info.details(self.session.as_deref(), width)
        };
        let mcp = !self.info.servers.is_empty();
        let room = height.saturating_sub(rows.len() + 3 + usize::from(mcp));
        let open = self.expanded[..2 + usize::from(mcp)]
            .iter()
            .filter(|o| **o)
            .count()
            .max(1);
        let gap = usize::from(room >= 9);
        let limit = (room.saturating_sub(gap * 3) / open).clamp(1, 10);
        for (i, (name, groups)) in [
            ("Available Tools", &self.info.tools),
            ("Available Skills", &self.info.skills),
        ]
        .into_iter()
        .enumerate()
        {
            if gap > 0 {
                rows.push(Row::default());
            }
            rows.push(self.section_label(i, name, total(groups), width));
            if self.expanded[i] {
                rows.extend(group_rows(
                    groups,
                    width,
                    limit,
                    self.info.loaded,
                    if i == 0 { "toolsets" } else { "categories" },
                ));
            }
        }
        if mcp {
            rows.push(self.section_label(2, "MCP Servers", self.info.servers.len(), width));
            if self.expanded[2] {
                rows.extend(
                    self.info
                        .servers
                        .iter()
                        .take(limit)
                        .map(|v| label(v, width, TEXT)),
                );
            }
        }
        if gap > 0 {
            rows.push(Row::default());
        }
        rows.push(summary(&self.info, width));
        rows
    }

    fn section_label(&self, index: usize, name: &str, count: usize, width: usize) -> Row {
        let marker = if self.expanded[index] { "▾" } else { "▸" };
        let count = if self.info.loaded {
            count.to_string()
        } else {
            "…".to_owned()
        };
        label(
            &format!("{marker} {name} ({count})  F{}", index + 2),
            width,
            ACCENT,
        )
    }
}
