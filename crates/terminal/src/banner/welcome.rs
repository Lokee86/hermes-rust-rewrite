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

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> Welcome {
        let mut info = Info::default();
        info.model = "chat".into();
        info.loaded = true;
        Welcome {
            info,
            profile: "default".into(),
            session: None,
            expanded: [true, false, false],
        }
    }

    #[test]
    fn compact_card_and_wordmark_fit_at_their_minimum_dimensions() {
        let card = card();
        for (w, h) in [(27, 20), (80, 8)] {
            assert_eq!(
                card.rows(w, h),
                [short(&title(), w), "/help for commands".to_owned()]
            );
        }
        assert!(card.rows(28, 9).join("\n").contains("╭"));
        assert!(card.rows(48, 9).last().unwrap().contains("Welcome"));
        let mut resumed = self::card();
        resumed.session = Some("existing".into());
        assert!(!resumed.rows(48, 9).join("\n").contains("Welcome"));
        let width = LOGO[0].width() + 2;
        for (w, h, logo) in [
            (width - 1, 19, false),
            (width, 18, false),
            (width, 19, true),
        ] {
            assert_eq!(card.rows(w, h)[0].contains("██"), logo);
        }
        let art = card.rows(width, 24);
        if std::env::var_os("NO_COLOR").is_none() {
            for (line, rgb) in art.iter().zip([
                "255;215;0",
                "255;215;0",
                "255;191;0",
                "255;191;0",
                "205;127;50",
                "205;127;50",
            ]) {
                assert!(line.contains(rgb));
            }
        }
        assert!(art[7].is_empty());
        assert!(card.rows(width, 23)[7].contains("╭"));
    }

    #[test]
    fn wide_layout_reserves_a_column_for_profile_details() {
        let mut card = card();
        for (w, h, wide) in [
            (75, 21, false),
            (76, 20, false),
            (76, 21, true),
            (90, 24, true),
        ] {
            let rows = card.rows(w, h);
            assert_eq!(
                rows.iter().any(|row| row.contains(MARK9[0])),
                wide,
                "{w}x{h}"
            );
            if wide {
                let tools = rows.iter().find(|r| r.contains("Available Tools")).unwrap();
                let (left, _) = tools.split_once('▾').unwrap();
                let mut vt = vt100::Parser::new(2, 100, 0);
                vt.process(left.as_bytes());
                assert_eq!(
                    usize::from(vt.screen().cursor_position().1),
                    5 + (w * 2 / 5).min(36)
                );
            }
        }
        card.info
            .tools
            .insert("example".into(), vec!["a".repeat(48)]);
        let content = card.rows(76, 21).join("\n");
        assert!(content.contains("example: "));
        assert!(content.contains(&format!("{}…", "a".repeat(28))));
        assert!(!content.contains(&"a".repeat(29)));
    }

    #[test]
    fn sections_share_the_available_space_across_open_panels() {
        let mut card = card();
        for i in 0..12 {
            card.info
                .tools
                .insert(format!("g{i:02}"), vec!["cmd".into()]);
            card.info
                .skills
                .insert(format!("s{i:02}"), vec!["skill".into()]);
            card.info.servers.push(format!("server{i:02}"));
        }
        card.expanded = [true; 3];
        let lines = |height| {
            card.sections(60, height, true)
                .into_iter()
                .map(|row| row.to_string())
                .collect::<Vec<_>>()
        };
        let rows = lines(14);
        for part in [
            "▾ Available Tools (12)  F2",
            "▾ Available Skills (12)  F3",
            "▾ MCP Servers (12)  F4",
            "g00: cmd",
            "(and 11 more toolsets...)",
            "(and 11 more categories...)",
            "server01",
        ] {
            assert!(rows.iter().any(|row| row == part), "{part} {rows:?}");
        }
        assert_eq!(rows.len(), 14);
        assert_eq!(lines(13).len(), 11);
        assert_eq!(lines(17).len(), 17);
        card.info.servers.clear();
        card.expanded = [true, false, true];
        let rows = card.sections(60, 12, true);
        assert_eq!(rows.len(), 12);
        assert!(
            rows.iter()
                .any(|row| row.to_string() == "(and 5 more toolsets...)")
        );
        assert!(rows.iter().any(|row| row.to_string() == "g06: cmd"));
        assert!(
            rows.iter()
                .any(|row| row.to_string() == "▸ Available Skills (12)  F3")
        );
    }
}
