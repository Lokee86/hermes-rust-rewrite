//! Measure the editable prefix in terminal cells, including when the cursor
//! is between a base character and a combining mark.
use super::{Editor, Theme, short};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) struct Composer {
    pub lines: Vec<String>,
    pub x: usize,
    pub y: usize,
}

fn wrapped(text: &str, cursor: usize, limit: usize) -> Composer {
    let mut lines = vec![];
    let mut row = String::new();
    let mut cells = 0;
    let mut position = (0, 0);
    for (i, part) in text.grapheme_indices(true) {
        let cluster = if part == "\t" { "    " } else { part };
        let w = if cluster == "\n" { 0 } else { cluster.width() };
        if cells + w > limit && cells > 0 {
            lines.push(std::mem::take(&mut row));
            cells = 0;
        }
        if (i..i + part.len()).contains(&cursor) {
            let inside = usize::from(cursor > i) * w;
            position = ((cells + inside).min(limit), lines.len());
        }
        if cluster == "\n" {
            lines.push(std::mem::take(&mut row));
            cells = 0;
        } else if w <= limit {
            row.push_str(cluster);
            cells += w;
        }
    }
    if cursor == text.len() {
        position = (cells, lines.len());
    }
    lines.push(row);
    Composer {
        lines,
        x: position.0,
        y: position.1,
    }
}

pub(super) fn render(
    editor: &Editor,
    width: usize,
    height: usize,
    theme: &Theme,
    busy: bool,
    profile: &str,
) -> Composer {
    let prompt = if width >= 90 && profile != "default" {
        format!("{} ❯ ", short(profile, 18))
    } else {
        "❯ ".into()
    };
    let indent = prompt.width().min(width.saturating_sub(1));
    let limit = width.saturating_sub(indent + 1).max(1);
    let mut content = wrapped(&editor.text, editor.cursor, limit);
    let count = (height / 3).clamp(1, 8);
    let start = (content.y + 1).saturating_sub(count);
    content.y -= start;
    content.x = (content.x + indent).min(width.saturating_sub(1));
    let hint = if busy {
        "Esc to interrupt · /queue a follow-up"
    } else {
        "Type a message or / for commands"
    };
    content.lines = content
        .lines
        .iter()
        .skip(start)
        .take(count)
        .enumerate()
        .map(|(i, text)| {
            let lead = if i == 0 && start == 0 {
                theme.text(&super::clip(&prompt, indent))
            } else {
                " ".repeat(indent)
            };
            let body = if editor.text.is_empty() {
                theme.muted(&super::clip(hint, limit))
            } else if editor.text.starts_with('/') {
                theme.accent(text)
            } else {
                theme.text(text)
            };
            format!("{lead}{body}")
        })
        .collect();
    content
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrap_keeps_unicode_cursor_on_the_right_row() {
        assert_eq!(wrapped("界a", 3, 1).lines, ["a"]);
        let text = "a界b\n🍓c";
        let c = wrapped(text, 4, 3);
        assert_eq!(c.lines, ["a界", "b", "🍓c"]);
        assert_eq!((c.x, c.y), (0, 1));
        let c = wrapped(text, text.len(), 3);
        assert_eq!((c.x, c.y), (3, 2));
        assert_eq!(wrapped("界\u{301}", 3, 2).x, 2);
        assert_eq!(wrapped("a\tb", 2, 5).lines, ["a    ", "b"]);
        assert_eq!(wrapped("x\n", 2, 1).lines, ["x", ""]);
    }
}
