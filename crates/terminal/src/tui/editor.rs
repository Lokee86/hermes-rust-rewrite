use crossterm::event::KeyCode;
use unicode_segmentation::UnicodeSegmentation;

const MAX_DRAFT_BYTES: usize = 128 * 1024;

#[derive(Default)]
pub(super) struct Editor {
    pub text: String,
    pub cursor: usize,
}

impl Editor {
    pub fn insert(&mut self, text: &str) {
        let mut text = clean(text);
        let remaining = MAX_DRAFT_BYTES.saturating_sub(self.text.len());
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Backspace => {
                let previous = self.previous();
                self.text.drain(previous..self.cursor);
                self.cursor = previous;
            }
            KeyCode::Delete => {
                self.text.drain(self.cursor..self.next());
            }
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Up => self.vertical(false),
            KeyCode::Down => self.vertical(true),
            _ => {}
        }
    }

    pub fn clear_line(&mut self) {
        let start = self.line_start();
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    pub fn delete_word(&mut self) {
        let end = self.cursor;
        while self.cursor > 0
            && self.text[..self.cursor]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
        {
            self.cursor = self.previous();
        }
        while self.cursor > 0
            && self.text[..self.cursor]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace())
        {
            self.cursor = self.previous();
        }
        self.text.drain(self.cursor..end);
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn vertical(&mut self, down: bool) {
        let start = self.line_start();
        let column = self.text[start..self.cursor].graphemes(true).count();
        let (target, end) = if down {
            let end = self.line_end();
            if end == self.text.len() {
                return;
            }
            let target = end + 1;
            (
                target,
                self.text[target..]
                    .find('\n')
                    .map_or(self.text.len(), |i| target + i),
            )
        } else {
            if start == 0 {
                return;
            }
            let end = start - 1;
            (self.text[..end].rfind('\n').map_or(0, |i| i + 1), end)
        };
        self.cursor = self.text[target..end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(end, |(i, _)| target + i);
    }
}

/// Never let gateway text or pasted drafts inject terminal escape/control sequences.
pub(super) fn clean(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => output.push(c),
            '\t' => output.push_str("    "),
            '\r' => {}
            c if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}') =>
                {}
            c => output.push(c),
        }
    }
    output
}
