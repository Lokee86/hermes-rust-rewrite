//! Bounded, reflowable display history. The profile gateway owns the durable transcript.
use super::{Theme, clip};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_LINES: usize = 4096;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Transcript {
    lines: VecDeque<Line>,
    tail: String,
    bytes: usize,
    code: bool,
    pub scroll: usize,
    layout: Option<(usize, String)>,
    cache: VecDeque<Vec<String>>,
    height: usize,
    last_height: usize,
}

struct Line {
    raw: String,
    code: bool,
}

impl Transcript {
    pub fn open(&self) -> bool {
        !self.tail.is_empty()
    }

    fn commit(&mut self) {
        let raw = std::mem::take(&mut self.tail);
        self.bytes += raw.len();
        let code = self.code;
        if body(&raw).1.trim_start().starts_with("```") {
            self.code = !code;
        }
        self.lines.push_back(Line { raw, code });
        while self.lines.len() > MAX_LINES || self.bytes > MAX_BYTES {
            let Some(old) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= old.raw.len();
            if let Some(rows) = self.cache.pop_front() {
                self.height -= rows.len();
            }
        }
    }

    pub fn append(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            self.tail.push_str(part.trim_end_matches('\n'));
            if let Some(excess) = self.tail.len().checked_sub(MAX_BYTES) {
                let start = self.tail.ceil_char_boundary(excess);
                self.tail.drain(..start);
            }
            if part.ends_with('\n') {
                self.commit();
            }
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add_signed(delta);
    }

    pub fn window(
        &mut self,
        header: &[String],
        width: usize,
        rows: usize,
        theme: &Theme,
    ) -> Vec<String> {
        if rows == 0 {
            return vec![];
        }
        let layout = (width, theme.skin.to_owned());
        if self.layout.as_ref() != Some(&layout) {
            self.cache.clear();
            self.height = 0;
            self.last_height = 0;
            self.layout = Some(layout);
        }
        for line in self.lines.iter().skip(self.cache.len()) {
            let rendered = render(&line.raw, line.code, width, theme);
            self.height += rendered.len();
            self.cache.push_back(rendered);
        }
        let tail = if self.open() {
            render(&self.tail, self.code, width, theme)
        } else {
            vec![]
        };
        // Hold the reader's place while new tokens arrive above the composer.
        let height = self.height + tail.len();
        if self.scroll > 0 && self.last_height > 0 {
            self.scroll = self
                .scroll
                .saturating_add(height.saturating_sub(self.last_height));
        }
        self.last_height = height;
        let total = header.len() + height;
        let extra = total.saturating_sub(rows);
        self.scroll = self.scroll.min(extra);
        let first = extra - self.scroll;
        let mut result: Vec<_> = header
            .iter()
            .chain(self.cache.iter().flatten())
            .chain(tail.iter())
            .skip(first)
            .take(rows)
            .cloned()
            .collect();
        if extra > 0 && width > 3 {
            let thumb = (rows * rows / total).max(1);
            let start = first * (rows - thumb) / extra;
            let handle = theme.accent("┃");
            let mut track = None;
            for (i, line) in result.iter_mut().enumerate() {
                let padding = width.saturating_sub(super::super::display_width(line));
                let marker = if (start..start + thumb).contains(&i) {
                    &handle
                } else {
                    track.get_or_insert_with(|| theme.muted("│"))
                };
                line.reserve(padding);
                line.reserve(marker.len());
                line.extend(std::iter::repeat_n(' ', padding));
                line.push_str(marker);
            }
        }
        result
    }
}

fn body(raw: &str) -> (&'static str, &str) {
    for (prefix, glyph) in [
        ("❯ ", "❯ "),
        ("You: ", "❯ "),
        ("☿ Mercury › ", "☿ "),
        ("Mercury: ", "☿ "),
        ("✗ ", "✗ "),
        ("┊ ", "┊ "),
    ] {
        if let Some(text) = raw.strip_prefix(prefix) {
            return (glyph, text);
        }
    }
    ("  ", raw)
}

fn render(raw: &str, code: bool, width: usize, theme: &Theme) -> Vec<String> {
    if width < 4 {
        return vec![clip(raw, width)];
    }
    let (marker, text) = body(raw);
    let text = text.replace('\t', "    ");
    let fence = text.trim_start().strip_prefix("```");
    let mut output = Vec::new();
    let prefix = match marker {
        "❯ " => {
            output.push(String::new());
            theme.text(marker)
        }
        "✗ " => theme.error(marker),
        "  " if code => theme.border("│ "),
        _ => theme.accent(marker),
    };
    let limit = width - 2;
    if let Some(language) = fence {
        let label = if code {
            "╰──".to_owned()
        } else {
            format!("╭── {language}")
        };
        output.push(format!("{prefix}{}", theme.border(&clip(&label, limit))));
        return output;
    }
    let mut buffer = String::new();
    let mut used = 0;
    for cluster in text.graphemes(true) {
        let cells = cluster.width();
        if used + cells > limit {
            output.push(decorate(
                &prefix,
                &buffer,
                output.last().is_none_or(String::is_empty),
                code,
                theme,
            ));
            buffer.clear();
            used = 0;
        }
        buffer.push_str(cluster);
        used += cells;
    }
    let first = output.last().is_none_or(String::is_empty);
    output.push(decorate(&prefix, &buffer, first, code, theme));
    output
}

fn decorate(prefix: &str, text: &str, first: bool, code: bool, theme: &Theme) -> String {
    let lead = if first { prefix } else { "  " };
    let content = if code {
        theme.code(text)
    } else if text.starts_with('#') && text.trim_start_matches('#').starts_with(' ') {
        theme.accent(text)
    } else if text.starts_with('/') {
        theme.muted(text)
    } else {
        theme.text(text)
    };
    format!("{lead}{content}")
}

#[cfg(test)]
mod tests {
    use super::*;
    const DARK: Theme<'static> = Theme { skin: "default" };

    #[test]
    fn streaming_reflows_the_current_reply_and_reuses_complete_lines() {
        let mut log = Transcript::default();
        log.append("You: hello\nMercury: ");
        assert!(log.open());
        let header = ["Welcome".into()];
        assert!(log.window(&header, 16, 0, &DARK).is_empty());
        log.append("hello");
        let rows = log.window(&header, 16, 8, &DARK);
        assert_eq!(
            rows,
            [
                "Welcome".into(),
                String::new(),
                format!("{}{}", DARK.text("❯ "), DARK.text("hello")),
                format!("{}{}", DARK.accent("☿ "), DARK.text("hello"))
            ]
        );
        log.append(" world!\n");
        assert!(!log.open());
        let rows = log.window(&[], 8, 6, &DARK);
        assert_eq!(rows.len(), 4);
        assert!(rows[2].contains("hello "));
        assert_eq!(rows[3], format!("  {}", DARK.text("world!")));
        assert_eq!(log.cache.len(), 2);
        assert_eq!(log.height, 4);
        let light = Theme { skin: "light" };
        assert_eq!(
            log.window(&[], 8, 6, &light)[3],
            format!("  {}", light.text("world!"))
        );
    }

    #[test]
    fn formatting_respects_code_blocks_headings_and_wrapped_unicode() {
        let mut log = Transcript::default();
        log.append("☿ Mercury › ");
        log.append("界界ab\n```rs\n# code\n```\n# head\n/ok\n✗ no\n┊ tool\n");
        let rows = log.window(&[], 8, 15, &DARK);
        assert_eq!(
            rows,
            [
                format!("{}{}", DARK.accent("☿ "), DARK.text("界界ab")),
                format!("{}{}", DARK.accent("  "), DARK.border("╭── rs")),
                format!("{}{}", DARK.border("│ "), DARK.code("# code")),
                format!("{}{}", DARK.border("│ "), DARK.border("╰──")),
                format!("{}{}", DARK.accent("  "), DARK.accent("# head")),
                format!("{}{}", DARK.accent("  "), DARK.muted("/ok")),
                format!("{}{}", DARK.error("✗ "), DARK.text("no")),
                format!("{}{}", DARK.accent("┊ "), DARK.text("tool")),
            ]
        );
        for text in ["#no", " plain"] {
            assert!(render(text, false, 10, &DARK)[0].ends_with(&DARK.text(text)));
        }
        assert_eq!(render("abcde", false, 3, &DARK), ["abc"]);
        let rows = render("You: a界b", false, 4, &DARK);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1], format!("{}{}", DARK.text("❯ "), DARK.text("a")));
        assert_eq!(rows[2], format!("  {}", DARK.text("界")));
        assert_eq!(rows[3], format!("  {}", DARK.text("b")));
    }

    #[test]
    fn scrollbar_tracks_the_visible_fraction_and_hides_at_exact_fit() {
        let mut log = Transcript::default();
        log.append("a\nb\nc\nd\ne\nf\ng\nh\n");
        let rows = log.window(&[], 4, 8, &DARK);
        assert_eq!(rows.len(), 8);
        assert!(rows[0].contains('a'));
        assert!(!rows[0].contains('┃'));
        assert_eq!(log.window(&[], 3, 4, &DARK), ["e", "f", "g", "h"]);
        for (scroll, thumb) in [(0, 2), (2, 1), (4, 0)] {
            log.scroll = scroll;
            let rows = log.window(&[], 4, 4, &DARK);
            for (index, row) in rows.iter().enumerate() {
                assert_eq!(super::super::super::display_width(row), 5);
                assert_eq!(row.contains('┃'), (thumb..thumb + 2).contains(&index));
            }
        }
        log.scroll = 0;
        let rows = log.window(&[], 4, 5, &DARK);
        assert_eq!(
            rows.iter().map(|r| r.contains('┃')).collect::<Vec<_>>(),
            [false, false, true, true, true]
        );
        log.append("i\n");
        log.window(&[], 4, 4, &DARK);
        assert_eq!(log.scroll, 0);
        log.scroll = 1;
        let rows = log.window(&[], 6, 4, &DARK);
        assert_eq!(log.scroll, 1);
        assert!(rows[0].contains('e'));
    }

    #[test]
    fn scrollbar_keeps_padding_and_styles_at_both_scroll_limits() {
        let theme = Theme { skin: "light" };
        let header = [theme.code("👩‍💻ab"), theme.error("12345678")];
        let mut log = Transcript::default();
        log.append("You: test\n");
        log.scroll_by(1);
        assert_eq!(
            log.window(&header, 8, 3, &theme),
            [
                format!("{}    {}", header[0], theme.accent("┃")),
                format!("{}{}", header[1], theme.accent("┃")),
                format!("        {}", theme.muted("│")),
            ]
        );
        log.scroll_by(-1);
        assert_eq!(
            log.window(&header, 8, 3, &theme),
            [
                format!("{}{}", header[1], theme.muted("│")),
                format!("        {}", theme.accent("┃")),
                format!(
                    "{}{}  {}",
                    theme.text("❯ "),
                    theme.text("test"),
                    theme.accent("┃")
                ),
            ]
        );
    }

    #[test]
    fn trimming_history_evicts_its_cached_rows_and_keeps_valid_unicode() {
        let mut log = Transcript::default();
        log.append("first\n");
        log.window(&[], 5, 2, &DARK);
        log.append(&"x\n".repeat(4095));
        assert_eq!(log.lines.len(), 4096);
        assert_eq!(log.bytes, 4100);
        log.append("y\n");
        assert_eq!(log.lines.len(), 4096);
        assert_eq!(log.bytes, 4096);
        assert!(log.cache.is_empty());
        assert_eq!(log.height, 0);
        let mut log = Transcript::default();
        let payload = "x".repeat(2_097_152);
        log.append(&payload);
        assert_eq!(log.tail, payload);
        log.append("\n");
        assert_eq!(log.bytes, 2_097_152);
        log.append("ok\n");
        assert_eq!(log.bytes, 2);
        assert_eq!(log.lines.len(), 1);
        log.append("excess");
        log.append(&payload);
        assert_eq!(log.tail, payload);
        log.append("\n界");
        log.append(&payload[1..]);
        assert_eq!(log.tail, payload[1..]);
    }
}
