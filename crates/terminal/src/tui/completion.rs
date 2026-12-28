use super::editor::{Editor, clean};
use crate::bridge::SlashCommand;
use crossterm::event::KeyCode;

pub(super) struct Completion {
    pub catalog: Vec<SlashCommand>,
    pub selected: usize,
    query: String,
    dismissed: Option<String>,
}

impl Default for Completion {
    fn default() -> Self {
        Self {
            catalog: crate::bridge::local_commands(),
            selected: 0,
            query: String::new(),
            dismissed: None,
        }
    }
}

impl Completion {
    pub fn reopen(&mut self) {
        self.dismissed = None;
        self.selected = 0;
        self.query.clear();
    }
    pub fn update(&mut self, commands: Vec<SlashCommand>) {
        self.catalog = commands
            .into_iter()
            .map(|command| SlashCommand {
                name: clean(&command.name)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                description: clean(&command.description).replace('\n', " "),
            })
            .collect();
        self.catalog
            .sort_by(|left, right| left.name.cmp(&right.name));
        self.catalog.dedup_by(|left, right| left.name == right.name);
        self.selected = 0;
    }

    pub fn candidates(&mut self, text: &str) -> Vec<(String, String)> {
        if self.query != text {
            self.query = text.into();
            self.selected = 0;
            self.dismissed = None;
        }
        if !text.starts_with('/') || text.ends_with(char::is_whitespace) {
            return Vec::new();
        }
        if self.dismissed.as_deref() == Some(text) {
            return Vec::new();
        }
        let prefix = text.to_lowercase();
        let rows: Vec<_> = self
            .catalog
            .iter()
            .filter(|command| command.name.to_lowercase().starts_with(&prefix))
            .map(|command| (command.name.clone(), command.description.clone()))
            .collect();
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        rows
    }

    pub fn key(&mut self, key: KeyCode, editor: &mut Editor) -> bool {
        if editor.cursor != editor.text.len() {
            return false;
        }
        let rows = self.candidates(&editor.text);
        if rows.is_empty() {
            return false;
        }
        if key == KeyCode::Enter && rows.iter().any(|(name, _)| name == &editor.text) {
            return false;
        }
        match key {
            KeyCode::Up => self.selected = (self.selected + rows.len() - 1) % rows.len(),
            KeyCode::Down => self.selected = (self.selected + 1) % rows.len(),
            KeyCode::Esc => self.dismissed = Some(editor.text.clone()),
            KeyCode::Tab => self.accept(editor, &rows),
            KeyCode::Enter if editor.text != rows[self.selected].0 => self.accept(editor, &rows),
            _ => return false,
        }
        true
    }

    fn accept(&mut self, editor: &mut Editor, rows: &[(String, String)]) {
        let command = format!("{} ", rows[self.selected].0);
        editor.clear();
        editor.insert(&command);
        self.selected = 0;
    }
}

#[derive(Default)]
pub(super) struct PromptHistory {
    entries: Vec<String>,
    index: Option<usize>,
    draft: String,
    cursor: usize,
}

impl PromptHistory {
    pub fn record(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if self.entries.last().is_none_or(|last| last != text) {
            self.entries.push(text.into());
        }
        if self.entries.len() > 1000 {
            self.entries.remove(0);
        }
        self.index = None;
    }

    pub fn navigate(&mut self, editor: &mut Editor, older: bool) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        if self.index.is_none() {
            if !older || editor.text[..editor.cursor].contains('\n') {
                return false;
            }
            self.draft = editor.text.clone();
            self.cursor = editor.cursor;
        }
        let next = match (self.index, older) {
            (None, true) => self.entries.len() - 1,
            (Some(index), true) => index.saturating_sub(1),
            (Some(index), false) => index + 1,
            _ => return false,
        };
        editor.clear();
        if next >= self.entries.len() {
            editor.insert(&self.draft);
            editor.cursor = self.cursor.min(editor.text.len());
            self.index = None;
        } else {
            editor.insert(&self.entries[next]);
            self.index = Some(next);
        }
        true
    }
}

pub(super) fn draw(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    app: &mut super::model::App,
) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
        widgets::{Block, Borders, Clear, Paragraph},
    };
    let rows = app.completion.candidates(&app.editor.text);
    if rows.is_empty() {
        return;
    }
    if app.editor.cursor != app.editor.text.len() {
        return;
    }
    let height = (rows.len().min(7) as u16 + 2).min(area.y);
    if height < 3 {
        return;
    }
    let popup = ratatui::layout::Rect::new(area.x, area.y - height, area.width, height);
    let first = app
        .completion
        .selected
        .saturating_sub(height.saturating_sub(3) as usize);
    let lines: Vec<_> = rows
        .into_iter()
        .enumerate()
        .skip(first)
        .take(height.saturating_sub(2) as usize)
        .map(|(index, (name, description))| {
            let style = if index == app.completion.selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(super::view::GOLD)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Rgb(210, 210, 210))
            };
            Line::from(vec![
                Span::styled(format!(" {name:<18} "), style),
                Span::styled(description, style),
            ])
        })
        .collect();
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Commands · ↑↓ select · Tab/Enter complete · Esc close "),
            )
            .style(Style::default().bg(Color::Rgb(20, 20, 20))),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    fn completion() -> Completion {
        let mut completion = Completion::default();
        completion.update(vec![
            SlashCommand {
                name: "/model".into(),
                description: "Choose model".into(),
            },
            SlashCommand {
                name: "/memory".into(),
                description: "Inspect memory".into(),
            },
        ]);
        completion
    }
    #[test]
    fn popup_filters_cycles_and_tab_completes_without_submission() {
        let mut completion = completion();
        let mut editor = Editor::default();
        editor.insert("/m");
        assert_eq!(completion.candidates(&editor.text).len(), 2);
        assert!(completion.key(KeyCode::Down, &mut editor));
        assert!(completion.key(KeyCode::Tab, &mut editor));
        assert_eq!(editor.text, "/model ");
        assert!(completion.candidates(&editor.text).is_empty());
    }
    #[test]
    fn escape_dismisses_until_query_changes_and_enter_accepts() {
        let mut completion = completion();
        let mut editor = Editor::default();
        editor.insert("/mo");
        assert!(completion.key(KeyCode::Esc, &mut editor));
        assert!(completion.candidates(&editor.text).is_empty());
        editor.insert("d");
        assert!(completion.key(KeyCode::Enter, &mut editor));
        assert_eq!(editor.text, "/model ");
        assert!(!completion.key(KeyCode::Enter, &mut editor));
    }
    #[test]
    fn prompt_history_restores_original_unsent_draft_and_cursor() {
        let mut history = PromptHistory::default();
        history.record("first");
        history.record("second");
        history.record("second");
        let mut editor = Editor::default();
        editor.insert("unsent 世界");
        editor.cursor = 3;
        assert!(history.navigate(&mut editor, true));
        assert_eq!(editor.text, "second");
        assert!(history.navigate(&mut editor, true));
        assert_eq!(editor.text, "first");
        history.navigate(&mut editor, false);
        history.navigate(&mut editor, false);
        assert_eq!(editor.text, "unsent 世界");
        assert_eq!(editor.cursor, 3);
    }
    #[test]
    fn multiline_up_edits_draft_instead_of_opening_history() {
        let mut history = PromptHistory::default();
        history.record("prior");
        let mut editor = Editor::default();
        editor.insert("one\ntwo");
        assert!(!history.navigate(&mut editor, true));
        assert_eq!(editor.text, "one\ntwo");
    }
}

#[test]
fn nested_commands_keep_the_separator() {
    let mut popup = Completion::default();
    popup.update(vec![SlashCommand {
        name: "/approvals manual".into(),
        description: "review".into(),
    }]);
    assert_eq!(popup.candidates("/approvals m")[0].0, "/approvals manual");
    assert!(popup.candidates("/approvalsmanual").is_empty());
}
