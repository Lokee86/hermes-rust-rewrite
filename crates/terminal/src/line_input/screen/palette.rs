//! The same entries drive the live picker, /help, and the gateway command list.
use super::{Editor, SlashCommand, Theme, short};
use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Palette {
    entries: Vec<SlashCommand>,
    selected: Option<usize>,
    dismissed: bool,
}

impl Palette {
    pub fn replace(&mut self, entries: Vec<SlashCommand>) {
        self.entries = entries;
        self.selected = None;
    }

    fn matches(&self, editor: &Editor) -> Vec<&SlashCommand> {
        if self.dismissed
            || !editor.text.starts_with('/')
            || editor.cursor != editor.text.len()
            || editor.text.contains('\n')
        {
            return vec![];
        }
        let query = editor.text.to_lowercase();
        let mut matches: Vec<_> = self
            .entries
            .iter()
            .filter(|c| c.name.to_lowercase().starts_with(&query))
            .collect();
        if matches.is_empty() && !query.contains(' ') {
            matches.extend(self.entries.iter().filter(|c| {
                c.name.to_lowercase().contains(&query[1..])
                    || c.description.to_lowercase().contains(&query[1..])
            }));
        }
        matches
    }

    pub fn handle(&mut self, editor: &mut Editor, key: KeyCode) -> bool {
        if !matches!(
            key,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Enter
                | KeyCode::Esc
        ) {
            self.clear();
            return false;
        }
        let choices = self.matches(editor);
        if choices.is_empty() {
            self.clear();
            return false;
        }
        let n = choices.len();
        let selected = self.selected.unwrap_or(0).min(n - 1);
        match key {
            KeyCode::Up | KeyCode::BackTab => self.selected = Some((selected + n - 1) % n),
            KeyCode::Down => self.selected = Some((selected + 1) % n),
            KeyCode::Esc => {
                self.dismissed = true;
                self.selected = None;
            }
            KeyCode::Enter if self.selected.is_none() => return false,
            _ => {
                editor.replace(format!("{} ", choices[selected].name));
                self.clear();
            }
        }
        true
    }

    pub fn clear(&mut self) {
        self.selected = None;
        self.dismissed = false;
    }

    pub fn rows(&self, editor: &Editor, width: usize, max: usize, theme: &Theme) -> Vec<String> {
        let matches = self.matches(editor);
        if matches.is_empty() || width < 15 || max < 3 {
            return vec![];
        }
        let selected = self.selected.unwrap_or(0).min(matches.len() - 1);
        let n = matches.len().min(max - 2).min(8);
        let start = selected.saturating_sub(n / 2).min(matches.len() - n);
        let label = short(
            &format!(" Commands  {}/{} ", selected + 1, matches.len()),
            width - 4,
        );
        let mut rows = vec![theme.border(&format!(
            "╭─{label}{}╮",
            "─".repeat(width - 3 - label.width())
        ))];
        let column = matches
            .iter()
            .map(|c| c.name.width())
            .max()
            .unwrap_or(0)
            .min(width / 2)
            .min(30);
        for (offset, item) in matches[start..start + n].iter().enumerate() {
            let active = offset + start == selected;
            let marker = if active { "❯" } else { " " };
            let name = short(&item.name, column);
            let description = short(&item.description, width.saturating_sub(column + 8));
            let text = format!(
                " {marker} {name}{}  {description}",
                " ".repeat(column - name.width())
            );
            let body = format!(
                "{text}{}",
                " ".repeat((width - 2).saturating_sub(text.width()))
            );
            let content = if active {
                theme.selected(&body)
            } else {
                theme.text(&body)
            };
            rows.push(format!(
                "{}{}{}",
                theme.border("│"),
                content,
                theme.border("│")
            ));
        }
        let hint = short(" ↑↓ select · Tab insert · Esc close ", width - 4);
        rows.push(theme.border(&format!(
            "╰─{hint}{}╯",
            "─".repeat(width - 3 - hint.width())
        )));
        rows
    }
}
