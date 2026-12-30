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
            if let Some(old) = self.lines.pop_front() {
                self.bytes -= old.raw.len();
            }
            if let Some(rows) = self.cache.pop_front() {
                self.height -= rows.len();
            }
        }
    }

    pub fn append(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            self.tail.push_str(part.trim_end_matches('\n'));
            if self.tail.len() > MAX_BYTES {
                let start = self.tail.ceil_char_boundary(self.tail.len() - MAX_BYTES);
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
            for (i, line) in result.iter_mut().enumerate() {
                let padding = width.saturating_sub(super::super::display_width(line));
                line.push_str(&" ".repeat(padding));
                line.push_str(&if (start..start + thumb).contains(&i) {
                    theme.accent("┃")
                } else {
                    theme.muted("│")
                });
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
