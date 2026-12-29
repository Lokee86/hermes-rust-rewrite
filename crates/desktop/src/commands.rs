//! Native command palette, ported from official Mercury v0.23.3.
//!
//! Sources: app/command-palette/index.tsx (`scoreItem`, `rankGroups`, root
//! groups, looped selection), app/floating-hud.ts, store/command-palette.ts,
//! lib/keybinds/{actions,combo}.ts, i18n/en.ts and the terminal contribution.
//! Only working native actions are offered. No plugin, gateway restart, paid
//! operation, empty destination or unimplemented appearance picker is invented.

use crate::i18n::tr;
use crate::appearance::text;
use crate::{Screen, ui};
use iced::{
    Alignment, Border, Color, Element, Fill, Length, Padding, Shadow, Task, Vector, keyboard,
    widget::{
        self, Space, button, column, container, mouse_area, row, scrollable, stack, text_input,
    },
};
use std::fmt;

pub(super) const INPUT_ID: &str = "mercury-command-palette-input";
const LIST_ID: &str = "mercury-command-palette-list";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    NewSession,
    Settings,
    Capabilities,
    Artifacts,
    Navigate(Screen),
    OpenFolder,
    AttachFile,
    Models,
    Accounts,
    About,
    ToggleSidebar,
    ToggleStatusbar,
    ToggleHud,
    TogglePet,
    FlipPanes,
    Files,
    Review,
    Terminal,
    NewTerminal,
    Stop,
    Decide(bool),
    QueueCurrent,
    ResumeQueue,
    Shortcuts,
    Welcome,
}

#[derive(Clone)]
pub enum Message {
    Query(String),
    Previous,
    Next,
    Activate,
    Choose(Command),
    Hover(Command),
    Close,
}
// Queries can contain pasted paths or conversation text. Do not log them.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Query(_) => "PaletteQuery",
            Self::Previous => "PalettePrevious",
            Self::Next => "PaletteNext",
            Self::Activate => "PaletteActivate",
            Self::Choose(_) => "PaletteChoose",
            Self::Hover(_) => "PaletteHover",
            Self::Close => "PaletteClose",
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    pub running: bool,
    pub composer_has_text: bool,
    pub can_attach: bool,
    pub queued: bool,
    pub terminal_visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    GoTo,
    Projects,
    Commands,
    CommandCenter,
    Settings,
}
impl Group {
    fn label(self) -> &'static str {
        match self {
            Self::GoTo => "Go to",
            Self::Projects => "Projects",
            Self::Commands => "Commands",
            Self::CommandCenter => "Command Center",
            Self::Settings => "Settings",
        }
    }
}
#[derive(Debug, Clone, Copy)]
struct Item {
    command: Command,
    group: Group,
    label: &'static str,
    keywords: &'static [&'static str],
    combo: Option<&'static str>,
    icon: &'static str,
    keep_open: bool,
}
impl Item {
    fn display_label(&self, portal: bool) -> &'static str {
        match (self.command, portal) {
            (Command::Artifacts, true) => tr("Library"),
            _ => tr(self.label),
        }
    }

    // The rail and sidebar can name the same destination differently. Search
    // both names in either shell, but keep one selectable row and key binding.
    fn rank(&self, needle: &str) -> u8 {
        if needle.is_empty() {
            return 100;
        }
        // Fuzzy search must not turn a partial query into a tool decision.
        if matches!(self.command, Command::Decide(_)) {
            return if [self.label, tr(self.label)]
                .into_iter()
                .chain(self.keywords.iter().copied())
                .any(|name| name.to_lowercase() == needle)
            {
                100
            } else {
                0
            };
        }
        let alias = match self.command {
            Command::Artifacts => Some("Library"),
            Command::Navigate(Screen::Cron) => Some("Cron jobs"),
            _ => None,
        };
        let mut best = 0;
        for name in std::iter::once(self.label).chain(alias) {
            best = best.max(score(name, self.keywords, needle));
            let translated = tr(name);
            if translated != name {
                best = best.max(score(translated, self.keywords, needle));
            }
        }
        best
    }
}

macro_rules! item {
    ($command:ident $(($screen:expr))?,$group:ident,$label:literal,$keys:expr,$combo:expr,$icon:literal) => {
        Item {
            command: Command::$command $(($screen))?,
            group: Group::$group,
            label: $label,
            keywords: $keys,
            combo: $combo,
            icon: $icon,
            keep_open: false,
        }
    };
}
// Group order and item order are intentional stable tiebreakers, as upstream.
const ITEMS: &[Item] = &[
    item!(
        NewSession,
        GoTo,
        "New session",
        &["chat", "create"],
        Some("mod+n"),
        "add"
    ),
    item!(
        Settings,
        GoTo,
        "Settings",
        &[],
        Some("mod+,"),
        "settings-gear"
    ),
    item!(
        Capabilities,
        GoTo,
        "Capabilities",
        &["skills", "tools", "toolsets", "mcp", "capabilities"],
        None,
        "symbol-misc"
    ),
    item!(Artifacts, GoTo, "Artifacts", &[], None, "files"),
    item!(
        Navigate(Screen::Cron),
        GoTo,
        "Routines",
        &["scheduled", "jobs", "cron"],
        None,
        "watch"
    ),
    item!(
        Navigate(Screen::Starmap),
        GoTo,
        "Star map",
        &[
            "starmap", "memory", "memories", "skills", "graph", "learning", "constellation",
        ],
        None,
        "sparkle"
    ),
    item!(
        OpenFolder,
        Projects,
        "Open folder as project…",
        &[
            "open",
            "folder",
            "directory",
            "project",
            "add",
            "import",
            "workspace"
        ],
        Some("mod+o"),
        "folder-opened"
    ),
    item!(AttachFile, Commands, "Attach file…", &["attachment", "upload", "image"], None, "files"),
    // Working view actions reuse the official keybind action copy. The terminal
    // toggle preserves the contribution's keepOpen and truthful state detail.
    item!(
        ToggleSidebar,
        Commands,
        "Toggle sessions sidebar",
        &["sidebar", "sessions", "show", "hide"],
        Some("mod+b"),
        "layout-sidebar-left"
    ),
    item!(ToggleStatusbar, Commands, "Toggle status bar", &["status", "bar", "show", "hide"], Some("mod+shift+s"), "layout-panel"),
    item!(Navigate(Screen::Pets), Commands, "Pet gallery", &["pet", "adopt", "petdex", "mascot"], None, "smiley"),
    item!(TogglePet, Commands, "Toggle desktop pet", &["pet", "mascot", "egg", "companion", "overlay"], None, "smiley"),
    item!(ToggleHud, Commands, "Toggle HUD mode", &["hud", "floating", "overlay", "spotlight", "band"], Some("mod+shift+h"), "comment-discussion"),
    item!(
        FlipPanes,
        Commands,
        "Swap sidebar sides",
        &["layout", "panes", "swap"],
        Some("mod+\\"),
        "arrow-swap"
    ),
    item!(
        Files,
        Commands,
        "Show file browser",
        &["files", "browser", "workspace"],
        None,
        "files"
    ),
    item!(
        Review,
        Commands,
        "Toggle review pane",
        &["review", "git", "diff", "source control"],
        Some("mod+g"),
        "git-branch"
    ),
    Item {
        command: Command::Terminal,
        group: Group::Commands,
        label: "Toggle terminal",
        keywords: &[
            "terminal", "shell", "console", "pty", "on", "off", "enable", "disable",
        ],
        combo: Some("ctrl+`"),
        icon: "terminal",
        keep_open: true,
    },
    item!(
        NewTerminal,
        Commands,
        "New terminal",
        &["terminal", "shell", "console", "pty"],
        Some("ctrl+shift+`"),
        "add"
    ),
    item!(
        Stop,
        Commands,
        "Stop",
        &["stop", "interrupt", "cancel"],
        Some("escape"),
        "debug-stop"
    ),
    Item {
        keep_open: true,
        ..item!(Decide(false), Commands, "Deny", &["decline"], None, "shield")
    },
    Item {
        keep_open: true,
        ..item!(Decide(true), Commands, "Allow once", &["approve"], None, "shield")
    },
    item!(
        QueueCurrent,
        Commands,
        "Queue message",
        &["queue", "message"],
        Some("mod+enter"),
        "list-ordered"
    ),
    item!(
        ResumeQueue,
        Commands,
        "Send next queued turn",
        &["queue", "resume", "send", "paused"],
        Some("mod+shift+k"),
        "play"
    ),
    item!(
        Navigate(Screen::Import),
        CommandCenter,
        "Import session",
        &["import", "claude", "codex", "conversation"],
        None,
        "cloud-download"
    ),
    item!(
        Models,
        Settings,
        "Model",
        &["settings", "model"],
        None,
        "symbol-misc"
    ),
    item!(
        Accounts,
        Settings,
        "Accounts",
        &[
            "settings",
            "accounts",
            "sign in",
            "oauth",
            "login",
            "subscription",
            "models",
            "anthropic",
            "openai"
        ],
        None,
        "account"
    ),
    item!(
        Welcome,
        Settings,
        "Welcome to Mercury",
        &["onboarding", "welcome", "make it yours", "artwork", "accent", "theme"],
        None,
        "home"
    ),
    item!(
        Shortcuts,
        Settings,
        "Keyboard shortcuts",
        &["keybinds", "shortcuts", "hotkeys", "keyboard"],
        Some("mod+/"),
        "keyboard"
    ),
    item!(
        About,
        Settings,
        "About",
        &["settings", "version", "about"],
        None,
        "info"
    ),
];

pub(super) fn restore_composer(was_open: bool, is_open: bool, command: Option<Command>) -> bool {
    was_open
        && !is_open
        && command.is_none_or(|action| {
            matches!(
                action,
                Command::ToggleSidebar
                    | Command::FlipPanes
                    | Command::Files
                    | Command::Review
                    | Command::Stop
                    | Command::Decide(_)
                    | Command::QueueCurrent
                    | Command::ResumeQueue
            )
        })
}

// Bind the two keyboard actions to the card visible when the palette opens.
// A later prompt must never inherit the user's selection, even on reconnect.
struct PendingReview {
    owner: std::sync::Weak<crate::remote::Connection>,
    session: String,
    epoch: u64,
    generation: u64,
    call: mercury_engine::ToolCall,
}

impl PendingReview {
    fn capture(app: &crate::Mercury) -> Option<Self> {
        let [approval] = app.approvals.as_slice() else {
            return None;
        };
        let review = Self {
            owner: std::sync::Arc::downgrade(app.chat.connection.as_ref()?),
            session: app.current.as_ref()?.id.clone(),
            epoch: app.run_id,
            generation: approval.generation,
            call: approval.call.clone(),
        };
        review.current(app).then_some(review)
    }

    fn current(&self, app: &crate::Mercury) -> bool {
        let [approval] = app.approvals.as_slice() else {
            return false;
        };
        matches!(app.screen, Screen::Chat | Screen::CommandCenter)
            && app
                .current
                .as_ref()
                .is_some_and(|chat| chat.id == self.session)
            && self.generation == approval.generation
            && self.call == approval.call
            && self.owner.upgrade().is_some_and(|owner| {
                app.plugin_target_is_current(&owner, &self.session, self.epoch)
            })
    }
}

impl crate::Mercury {
    pub(super) fn refresh_palette_context(&mut self) {
        if !self.commands.is_open() {
            self.commands.review = PendingReview::capture(self);
        } else if self
            .commands
            .review
            .as_ref()
            .is_some_and(|review| !review.current(self))
        {
            self.commands.review = None;
        }
        let context = self.palette_context();
        self.commands.set_context(context);
        self.commands
            .set_bindings(self.shortcuts.palette_bindings());
    }

    pub(super) fn answer_palette_review(&mut self, allow: bool) -> Task<crate::Message> {
        let Some(review) = self.commands.review.take() else {
            return Task::none();
        };
        self.commands.close();
        if !review.current(self) {
            return Task::none();
        }
        self.update(crate::Message::Approve(
            review.call.id,
            review.generation,
            allow,
        ))
    }

    pub(super) fn answer_pending_approval(
        &mut self,
        allow: bool,
        window: iced::window::Id,
        event: &keyboard::Event,
    ) -> Task<crate::Message> {
        if self.webview.window != Some(window)
            || !self.main_window_uncovered()
            || self.vault.has_dialog()
            || self.reasoning.anchor.is_some()
            || self.layout_menu || self.attach_menu || self.statusbar.menu.is_some()
            || matches!(event, keyboard::Event::KeyPressed { repeat: true, .. })
        {
            return Task::none();
        }
        let Some(review) = PendingReview::capture(self) else {
            return Task::none();
        };
        self.update(crate::Message::Approve(
            review.call.id,
            review.generation,
            allow,
        ))
    }
}

#[derive(Default)]
pub struct Commands {
    review: Option<PendingReview>,
    open: bool,
    pub(super) query: String,
    selected: usize,
    context: Context,
    bindings: Vec<(Command, Vec<String>)>,
}
impl Commands {
    /// Fresh opening resets search/highlight, matching the remounted TS body.
    pub fn open(&mut self) -> Task<Message> {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        widget::operation::focus(INPUT_ID)
    }
    pub fn close(&mut self) {
        self.review = None;
        self.open = false;
        self.query.clear();
        self.selected = 0;
    }
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn focus(&self) -> Task<Message> {
        widget::operation::focus(INPUT_ID)
    }
    pub fn set_bindings(&mut self, bindings: Vec<(Command, Vec<String>)>) {
        self.bindings = bindings;
    }
    pub fn set_context(&mut self, context: Context) {
        if self.context == context {
            return;
        }
        let selected = self.selected_command();
        self.context = context;
        let items = self.visible();
        self.selected = selected
            .and_then(|command| items.iter().position(|item| item.command == command))
            .unwrap_or(0);
    }
    pub(super) fn selected_label(&self, portal: bool) -> Option<&'static str> {
        if !self.is_open() { return None; }
        self.visible().get(self.selected).map(|item| item.display_label(portal))
    }
    pub fn selected_command(&self) -> Option<Command> {
        self.visible().get(self.selected).map(|item| item.command)
    }
    pub fn update(&mut self, message: Message) -> (Task<Message>, Option<Command>) {
        if !self.open {
            return (Task::none(), None);
        }
        match message {
            Message::Query(query) => {
                self.query = query;
                self.selected = 0;
                return (
                    widget::operation::snap_to(LIST_ID, scrollable::RelativeOffset::START),
                    None,
                );
            }
            Message::Previous => {
                let count = self.visible().len();
                if count > 0 {
                    self.selected = if self.selected == 0 {
                        count - 1
                    } else {
                        self.selected - 1
                    };
                }
            }
            Message::Next => {
                let count = self.visible().len();
                if count > 0 {
                    self.selected = (self.selected + 1) % count;
                }
            }
            Message::Hover(command) => {
                if let Some(index) = self
                    .visible()
                    .iter()
                    .position(|item| item.command == command)
                {
                    self.selected = index;
                }
                return (Task::none(), None);
            }
            Message::Close => {
                self.close();
                return (Task::none(), None);
            }
            Message::Activate => return self.select(self.selected_command()),
            Message::Choose(command) => return self.select(Some(command)),
        }
        let count = self.visible().len();
        let y = if count > 1 {
            self.selected as f32 / (count - 1) as f32
        } else {
            0.0
        };
        (
            widget::operation::snap_to(LIST_ID, scrollable::RelativeOffset { x: 0.0, y }),
            None,
        )
    }
    fn select(&mut self, command: Option<Command>) -> (Task<Message>, Option<Command>) {
        let Some(item) = command.and_then(|command| {
            self.visible()
                .into_iter()
                .find(|item| item.command == command)
        }) else {
            return (Task::none(), None);
        };
        if !item.keep_open {
            self.close();
        }
        (Task::none(), Some(item.command))
    }
    fn visible(&self) -> Vec<&'static Item> {
        let allowed = |item: &&Item| match item.command {
            Command::NewSession | Command::OpenFolder => !self.context.running,
            Command::AttachFile => self.context.can_attach,
            Command::Stop => self.context.running,
            Command::Decide(_) => self.review.is_some(),
            Command::QueueCurrent => self.context.composer_has_text,
            Command::ResumeQueue => self.context.queued && !self.context.running,
            _ => true,
        };
        let needle = self.query.trim().to_lowercase();
        let mut groups: Vec<Vec<(&Item, u8)>> = Vec::new();
        for group in [
            Group::GoTo,
            Group::Projects,
            Group::Commands,
            Group::CommandCenter,
            Group::Settings,
        ] {
            let mut scored: Vec<_> = ITEMS
                .iter()
                .filter(allowed)
                .filter(|item| item.group == group)
                .map(|item| (item, item.rank(&needle)))
                .filter(|(_, grade)| *grade > 0)
                .collect();
            // sort_by is stable: curated order breaks equal scores.
            scored.sort_by_key(|entry| std::cmp::Reverse(entry.1));
            if !scored.is_empty() {
                groups.push(scored);
            }
        }
        if !needle.is_empty() {
            groups.sort_by(|a, b| b[0].1.cmp(&a[0].1));
        }
        groups.into_iter().flatten().map(|(item, _)| item).collect()
    }
    /// Full-size transparent click-away layer, with the official compact HUD.
    /// Parent stacks this above its regular shell and intercepts its key events.
    pub fn view(&self, dark: bool, portal: bool) -> Element<'_, Message> {
        if !self.open {
            return Space::new().into();
        }
        widget::responsive(move |size| {
            let top = if size.width < 704.0 { 40.0 } else { 12.0 };
            stack![
                mouse_area(container(Space::new()).width(Fill).height(Fill))
                    .on_press(Message::Close),
                container(self.card(dark, portal))
                    .width(Fill)
                    .height(Fill)
                    .align_x(Alignment::Center)
                    .padding(Padding {
                        top,
                        right: 16.0,
                        bottom: 16.0,
                        left: 16.0
                    }),
            ]
            .width(Fill)
            .height(Fill)
            .into()
        })
        .into()
    }
    fn card(&self, dark: bool, portal: bool) -> Element<'_, Message> {
        let p = ui::palette(dark);
        let search = text_input(tr("Search sessions, views, and actions"), &self.query)
            .id(INPUT_ID)
            .on_input(Message::Query)
            .on_submit(Message::Activate)
            .padding([10, 0])
            .size(12);
        let input = row![
            ui::icon("search", 14, p.muted),
            crate::wayland::dismissible_input(search, Message::Close),
            button(text("esc").size(10).color(p.muted))
                .on_press(Message::Close)
                .padding([2, 5])
                .style(button::text)
        ]
        .spacing(9)
        .align_y(Alignment::Center);
        let mut list = column![].spacing(1);
        let mut previous = None;
        let items = self.visible();
        if items.is_empty() {
            list = list.push(
                container(text(tr("No matching results found.")).size(12).color(p.muted))
                    .padding([24, 12])
                    .width(Fill)
                    .center_x(Fill),
            );
        }
        for (index, item) in items.iter().enumerate() {
            if previous != Some(item.group) {
                list = list.push(
                    container(
                        text(tr(item.group.label()).to_uppercase())
                            .size(10)
                            .color(p.accent)
                            .font(iced::Font {
                                weight: iced::font::Weight::Semibold,
                                ..crate::appearance::font()
                            }),
                    )
                    .padding(Padding {
                        top: 10.0,
                        right: 10.0,
                        bottom: 3.0,
                        left: 10.0,
                    }),
                );
                previous = Some(item.group);
            }
            let selected = index == self.selected;
            let command = item.command;
            let mut contents = row![
                ui::icon(item.icon, 14, if selected { p.foreground } else { p.muted }),
                text(item.display_label(portal)).size(12)
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if let (Command::Decide(_), Some(review)) = (command, &self.review) {
                contents = contents.push(text(review.call.name.as_str()).size(12).color(p.muted));
            }
            if item.command == Command::Terminal {
                contents = contents.push(
                    text(if self.context.terminal_visible {
                        "on"
                    } else {
                        "off"
                    })
                    .size(11)
                    .color(p.muted),
                );
            }
            contents = contents.push(Space::new().width(Fill));
            let rebound = self
                .bindings
                .iter()
                .find(|(command, _)| *command == item.command);
            let combo = rebound
                .map(|(_, combos)| combos.first().map(String::as_str))
                .unwrap_or(item.combo);
            if let Some(combo) = combo {
                contents = contents.push(text(crate::shortcuts::format_combo(combo)).size(10).color(p.muted));
            }
            let action = button(contents)
                .on_press(Message::Choose(command))
                .padding([5, 8])
                .width(Fill)
                .style(move |_, status| {
                    let background = if selected
                        || matches!(status, button::Status::Hovered | button::Status::Pressed)
                    {
                        Some(p.secondary.into())
                    } else {
                        None
                    };
                    button::Style {
                        background,
                        text_color: p.foreground,
                        border: Border {
                            radius: 5.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                });
            // Pointer motion, rather than mere entry on opening/reflow, changes
            // highlight. A parked cursor cannot steal the keyboard selection.
            list = list.push(mouse_area(action).on_move(move |_| Message::Hover(command)));
        }
        let listing = scrollable(container(list).padding([0, 4]))
            .id(LIST_ID)
            .height(Length::Shrink);
        let listing = container(listing).max_height(400);
        container(column![
            container(input).padding([0, 12]),
            widget::rule::horizontal(1),
            listing,
            Space::new().height(6)
        ])
        .max_width(544)
        .style(move |_| container::Style {
            background: Some(p.background.into()),
            text_color: Some(p.foreground),
            border: Border {
                radius: 12.0.into(),
                width: 1.0,
                color: p.border,
            },
            shadow: Shadow {
                color: Color {
                    a: 0.18,
                    ..Color::BLACK
                },
                offset: Vector::new(0.0, 8.0),
                blur_radius: 24.0,
            },
            ..Default::default()
        })
        .into()
    }
}

/// Exact integer-percent equivalent of official scoreItem's 1/.9/.85/.8/.7/.6/.4.
/// Every word must match label OR keywords. Label matches outrank keyword-only.
fn score(label: &str, keywords: &[&str], needle: &str) -> u8 {
    let label = label.to_lowercase();
    let keys = keywords.join(" ").to_lowercase();
    let terms: Vec<_> = needle.split_whitespace().collect();
    if terms
        .iter()
        .any(|term| !label.contains(term) && !keys.contains(term))
    {
        return 0;
    }
    if label == needle {
        return 100;
    }
    if label.starts_with(needle) {
        return 90;
    }
    let words: Vec<_> = label
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    if words.contains(&needle) {
        return 85;
    }
    if words.iter().any(|word| word.starts_with(needle)) {
        return 80;
    }
    if label.contains(needle) {
        return 70;
    }
    if terms.iter().all(|term| label.contains(term)) {
        return 60;
    }
    40
}

/// Route these only while the palette is open, before composer/global shortcuts.
pub fn key_message(event: &keyboard::Event) -> Option<Message> {
    let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
        return None;
    };
    if !modifiers.is_empty() {
        return None;
    }
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::ArrowUp) => Some(Message::Previous),
        keyboard::Key::Named(keyboard::key::Named::ArrowDown) => Some(Message::Next),
        keyboard::Key::Named(keyboard::key::Named::Enter) => Some(Message::Activate),
        keyboard::Key::Named(keyboard::key::Named::Escape) => Some(Message::Close),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restore_focus_after_a_decision_or_dismissal_without_stealing_from_other_screens() {
        for action in [Some(Command::Decide(true)), Some(Command::Decide(false)), None] {
            assert!(restore_composer(true, false, action));
            assert!(!restore_composer(false, false, action));
            assert!(!restore_composer(true, true, action));
        }
        assert!(!restore_composer(true, false, Some(Command::Settings)));
    }

    #[tokio::test]
    async fn keyboard_decisions_require_the_original_visible_tool_and_connection() {
        use crate::{
            Approval, Message as AppMessage, ToolCall,
            interaction_tests::{Window, element_texts, in_isolated_profile},
        };
        if !in_isolated_profile() {
            return;
        }
        let root = std::path::PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
        let config = mercury_engine::Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "keyboard-fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let (gateway, _owner) = crate::interaction_tests::start_local_profile(config.clone()).await;
        let mut window = Window::new();
        window
            .until(|app| app.chat.ready && app.current.is_some())
            .await;
        let app = &mut window.app;
        app.screen = Screen::Chat;
        app.composer = iced::widget::text_editor::Content::with_text("Draft to keep");
        let approval = || Approval {
            generation: 17,
            call: ToolCall {
                id: "request-3".into(),
                name: "list_files".into(),
                arguments: "private arguments".into(),
            },
        };
        let open = |app: &mut crate::Mercury, query: &str| {
            let _ = app.update(AppMessage::OpenCommands);
            let _ = app.update(AppMessage::Commands(Message::Query(query.into())));
            app.commands.selected_command()
        };
        // New prompts cannot change the meaning of an already open palette.
        assert_eq!(open(app, "Allow once"), None);
        app.approvals.push(approval());
        app.refresh_palette_context();
        assert!(app.commands.review.is_none());
        let _ = app.update(AppMessage::Commands(Message::Close));
        app.approvals.push(approval());
        assert_eq!(open(app, "Deny"), None);
        app.commands.close();
        app.approvals.pop();

        assert_eq!(open(app, "Deny"), Some(Command::Decide(false)));
        let labels = element_texts(app.commands.card(false, false).map(AppMessage::Commands));
        assert!(labels.iter().any(|label| label == "list_files"));
        assert!(
            labels
                .iter()
                .all(|label| !label.contains("private arguments"))
        );
        let _ = app.update(AppMessage::Commands(Message::Close));
        assert!(app.commands.review.is_none());
        assert_eq!(app.composer.text(), "Draft to keep");

        assert_eq!(open(app, "Allow once"), Some(Command::Decide(true)));
        app.approvals[0].generation += 1;
        let _ = app.update(AppMessage::Commands(Message::Activate));
        assert!(app.commands.review.is_none());
        assert!(app.commands.is_open());
        app.approvals[0].generation -= 1;
        app.refresh_palette_context();
        assert_eq!(app.commands.selected_command(), None);
        app.commands.close();

        assert_eq!(open(app, "approve"), Some(Command::Decide(true)));
        let review = app.commands.review.take().unwrap();
        assert!(review.current(app));
        app.approvals[0].call.arguments.push('!');
        assert!(!review.current(app));
        app.approvals[0] = approval();
        app.approvals.push(approval());
        assert!(!review.current(app));
        app.approvals.pop();
        app.run_id += 1;
        assert!(!review.current(app));
        app.run_id -= 1;
        app.chat.ready = false;
        assert!(!review.current(app));
        app.chat.ready = true;
        app.screen = Screen::Provider;
        assert!(!review.current(app));
        app.screen = Screen::CommandCenter;
        assert!(review.current(app));
        app.current.as_mut().unwrap().id.push('2');
        assert!(!review.current(app));
        app.current.as_mut().unwrap().id.pop();
        assert!(review.current(app));
        let old = app.chat.connection.replace(crate::remote::Connection::new(
            root,
            crate::remote::Route::Local,
            config,
        ));
        assert!(!review.current(app));
        app.commands.review = Some(review);
        let stale = app.answer_palette_review(true);
        assert!(iced_runtime::task::into_stream(stale).is_none());
        app.chat.connection = old;
        assert_eq!(open(app, "Deny"), Some(Command::Decide(false)));
        let (_, decision) = app.commands.update(Message::Activate);
        assert_eq!(decision, Some(Command::Decide(false)));
        let task = app.palette_command(decision.unwrap());
        assert!(iced_runtime::task::into_stream(task).is_some());
        assert!(!app.commands.is_open());
        assert!(app.commands.review.is_none());
        assert!(iced_runtime::task::into_stream(app.answer_palette_review(false)).is_none());
        assert_eq!(app.composer.text(), "Draft to keep");

        let _ = app.update(AppMessage::Onboarding(crate::onboarding::Action::Close));
        assert!(app.main_window_uncovered());
        // Only a fresh press in the uncovered main window may answer the card.
        use keyboard::{Key, Location, Modifiers, key::{Code, Named, Physical}};
        let main = app.webview.window.unwrap();
        let decide = |app: &mut crate::Mercury, window, repeat, allow| {
            let (key, code) = if allow { (Named::Enter, Code::Enter) } else { (Named::Backspace, Code::Backspace) };
            let event = keyboard::Event::KeyPressed {
                key: Key::Named(key),
                modified_key: Key::Named(key),
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::COMMAND | Modifiers::ALT,
                text: None,
                repeat,
            };
            iced_runtime::task::into_stream(app.dispatch_keyboard(event, iced::event::Status::Captured, window)).is_some()
        };
        app.approvals.clear();
        assert!(!decide(app, main, false, true));
        app.approvals.push(approval());
        for allow in [true, false] {
            assert!(!decide(app, iced::window::Id::unique(), false, allow));
            assert!(!decide(app, main, true, allow));
            app.models.picker = true;
            assert!(!decide(app, main, false, allow));
            app.models.picker = false;
            app.layout_menu = true;
            assert!(!decide(app, main, false, allow));
            app.layout_menu = false;
            app.attach_menu = true;
            assert!(!decide(app, main, false, allow));
            app.attach_menu = false;
            app.statusbar.menu = Some(crate::statusbar::Menu::Resources);
            assert!(!decide(app, main, false, allow));
            app.statusbar.menu = None;
            app.reasoning.anchor = Some(iced::Rectangle::default());
            assert!(!decide(app, main, false, allow));
            app.reasoning.anchor = None;
        }
        // The reasoning menu handles Enter before the approval shortcut. Exercise
        // the vault guard independently, with only the empty credential form open.
        {
            use crate::vault;
            use iced::futures::StreamExt;
            let load = vault::update(app, vault::Message::Refresh);
            let mut actions = iced_runtime::task::into_stream(load).unwrap();
            while let Some(action) = actions.next().await {
                if let iced_runtime::Action::Output(AppMessage::Vault(message)) = action {
                    let _ = vault::update(app, message);
                }
            }
            let _ = vault::update(app, vault::Message::Add);
            assert!(app.vault.has_dialog());
            assert!(!decide(app, main, false, true));
            assert!(!decide(app, main, false, false));
            let _ = vault::update(app, vault::Message::Cancel);
            assert!(!app.vault.has_dialog());
        }
        assert!(decide(app, main, false, true));
        assert!(decide(app, main, false, false));
        app.approvals.push(approval());
        assert!(!decide(app, main, false, false));
        app.approvals.pop();
        app.screen = Screen::Provider;
        assert!(!decide(app, main, false, true));

        let key = |ch: &str, modifiers| keyboard::Event::KeyPressed {
            key: Key::Character(ch.into()),
            modified_key: Key::Character(ch.into()),
            physical_key: Physical::Code(Code::Slash),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        let slash = key("/", Modifiers::empty());
        assert!(iced_runtime::task::into_stream(app.focus_composer_shortcut(&slash)).is_none());
        app.screen = Screen::Chat;
        app.layout_menu = true;
        assert!(iced_runtime::task::into_stream(app.focus_composer_shortcut(&slash)).is_none());
        app.layout_menu = false;
        app.attach_menu = true;
        assert!(iced_runtime::task::into_stream(app.focus_composer_shortcut(&slash)).is_none());
        app.attach_menu = false;
        let _ = app.focus_composer_shortcut(&key("/", Modifiers::COMMAND));
        let _ = app.focus_composer_shortcut(&key("x", Modifiers::empty()));
        assert_eq!(app.composer.text(), "Draft to keep");
        let _ = app.focus_composer_shortcut(&slash);
        assert_eq!(app.composer.text().matches('/').count(), 1);
        window.dispatch(AppMessage::Close);
        drop(window);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn tool_decisions_do_not_match_partial_or_unrelated_searches() {
        for (decision, label, alias) in [
            (false, "Deny", "decline"),
            (true, "Allow once", "approve"),
        ] {
            let item = ITEMS.iter().find(|item| item.command == Command::Decide(decision)).unwrap();
            assert_eq!(item.rank(""), 100);
            assert_eq!(item.rank(&label.to_lowercase()), 100);
            assert_eq!(item.rank(&tr(label).to_lowercase()), 100);
            assert_eq!(item.rank(alias), 100);
            for partial in ["a", "tool", "allow", "de", "approval", "once", "approv", "settings"] {
                assert_eq!(item.rank(partial), 0);
            }
        }
    }

    #[test]
    fn original_score_grades_and_all_terms_match() {
        assert_eq!(score("Tools", &[], "tools"), 100);
        assert_eq!(score("Tools and skills", &[], "tools"), 90);
        assert_eq!(score("Workspace Tools", &[], "tools"), 85);
        assert_eq!(score("Workspace Toolsets", &[], "tools"), 80);
        assert_eq!(score("Toolsets", &[], "ool"), 70);
        assert_eq!(
            score("Workspace file browser", &[], "browser workspace"),
            60
        );
        assert_eq!(score("Capabilities", &["tools"], "tools"), 40);
        assert_eq!(
            score("Capabilities", &["tools", "skills"], "tools missing"),
            0
        );
    }
    #[test]
    fn both_scripts_and_english_find_the_same_command() {
        use crate::i18n::{Language, activate};
        for (language, query) in [(Language::Simplified, "新建终端"), (Language::Traditional, "新增終端機")] {
            activate(Some(language));
            let mut palette = Commands::default();
            let _ = palette.open();
            for term in [query, "new terminal"] {
                let _ = palette.update(Message::Query(term.to_owned()));
                assert_eq!(palette.selected_command(), Some(Command::NewTerminal));
            }
            palette.set_context(Context { can_attach: true, ..Context::default() });
            for term in ["attach file", "upload", tr("Attach file…")] {
                let _ = palette.update(Message::Query(term.into()));
                assert_eq!(palette.selected_command(), Some(Command::AttachFile));
            }
            for item in ITEMS {
                assert_ne!(tr(item.label), item.label, "missing translation for {}", item.label);
            }
        }
    }

    #[test]
    fn go_to_finds_the_rail_and_sidebar_names_in_each_language() {
        use crate::i18n::{Language, activate};
        let mut palette = Commands::default();
        let _ = palette.open();
        for (language, library, artifacts, routines, cron, map) in [
            (Language::English, "Library", "Artifacts", "Routines", "Cron jobs", "Star map"),
            (Language::Simplified, "资料库", "生成内容", "例行任务", "定时任务", "星图"),
            (Language::Traditional, "資料庫", "產出內容", "例行工作", "排程工作", "星圖"),
        ] {
            activate(Some(language));
            for (query, command, classic, portal) in [
                (library, Command::Artifacts, artifacts, library),
                (artifacts, Command::Artifacts, artifacts, library),
                (routines, Command::Navigate(Screen::Cron), routines, routines),
                (cron, Command::Navigate(Screen::Cron), routines, routines),
                (map, Command::Navigate(Screen::Starmap), map, map),
            ] {
                let _ = palette.update(Message::Query(query.into()));
                let results = palette.visible();
                assert_eq!(results.len(), 1, "{query}");
                let item = results[0];
                assert_eq!((item.group, item.command), (Group::GoTo, command));
                assert_eq!(item.display_label(false), classic);
                assert_eq!(item.display_label(true), portal);
            }
        }
    }

    #[test]
    fn go_to_opens_the_selected_page_without_sending_the_draft() {
        use crate::{Mercury, Message as AppMessage, Screen};
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.composer = iced::widget::text_editor::Content::with_text("Keep this draft");
            for (query, screen) in [
                ("scheduled jobs", Screen::Cron),
                ("constellation", Screen::Starmap),
                ("pet gallery", Screen::Pets),
                ("library", Screen::Artifacts),
            ] {
                let _ = app.update(AppMessage::OpenCommands);
                let _ = app.update(AppMessage::Commands(Message::Query(query.into())));
                let _ = app.update(AppMessage::Commands(Message::Activate));
                assert_eq!(app.screen, screen, "{query}");
                assert!(!app.commands.is_open());
                assert_eq!(app.composer.text(), "Keep this draft");
            }
        });
    }

    #[test]
    fn palette_keeps_candidate_keys_in_the_ime_and_resumes_navigation_after_commit() {
        crate::interaction_tests::isolated_ui_test(|| {
            use iced::advanced::{clipboard, input_method::Event as Ime, mouse, renderer::Headless, widget::operation::focusable};
            use iced::keyboard::{Key, key::{Named, NativeCode, Physical}};
            use iced_runtime::{UserInterface, user_interface::Cache};

            let (mut app, _boot) = crate::Mercury::new();
            let _ = app.update(crate::Message::OpenCommands);
            let mut renderer = iced::futures::executor::block_on(
                iced::Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia"))
            ).unwrap();
            let mut ui = UserInterface::build(app.commands.view(false, false), iced::Size::new(900., 620.), Cache::new(), &mut renderer);
            ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(INPUT_ID)));
            let key = |name| iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(name), modified_key: Key::Named(name),
                physical_key: Physical::Unidentified(NativeCode::Unidentified),
                location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                text: None, repeat: false,
            });
            let events = [
                iced::Event::InputMethod(Ime::Preedit("zhong".into(), None)),
                key(Named::ArrowDown), key(Named::ArrowUp), key(Named::Escape), key(Named::Enter),
                iced::Event::InputMethod(Ime::Commit("中".into())),
                key(Named::ArrowDown), key(Named::ArrowUp), key(Named::Enter), key(Named::Escape),
            ];
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(&events, mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
            drop(ui);
            assert!(matches!(messages.as_slice(), [Message::Query(q), Message::Activate, Message::Close] if q == "中"), "{messages:?}");

            // The global keyboard listener also receives captured keys. Only the
            // two arrows after commit should move the selection through that path.
            app.voice.recording = true;
            for ((event, status), index) in events.into_iter().zip(statuses).zip([0, 0, 0, 0, 0, 0, 1, 0, 0, 0]) {
                if let iced::Event::Keyboard(event) = event {
                    let _ = app.dispatch_keyboard(event, status, iced::window::Id::unique());
                    assert!(app.commands.is_open());
                    assert_eq!(app.commands.selected, index);
                    assert!(app.voice.recording);
                }
            }
            let iced::Event::Keyboard(escape) = key(Named::Escape) else { unreachable!() };
            let _ = app.dispatch_keyboard(escape, iced::event::Status::Ignored, iced::window::Id::unique());
            assert!(!app.voice.recording);
        });
    }

    #[test]
    fn rendered_group_labels_use_semibold_in_the_ui_family() {
        use iced_core::{
            layout::Limits,
            renderer::Headless,
            text::Paragraph,
            widget::{Tree, text::State},
        };
        type LabelState = State<<iced::Renderer as iced_core::text::Renderer>::Paragraph>;
        fn texts(tree: &Tree, found: &mut Vec<(String, iced::Font)>) {
            if tree.tag == iced_core::widget::tree::Tag::of::<LabelState>() {
                let state = tree.state.downcast_ref::<LabelState>();
                found.push((state.content().to_owned(), state.raw().font()));
            }
            for child in &tree.children {
                texts(child, found);
            }
        }

        crate::interaction_tests::isolated_ui_test(|| {
            let mut palette = Commands::default();
            let _ = palette.open();
            let _ = palette.update(Message::Query("terminal".into()));
            let heading = tr(Group::Commands.label()).to_uppercase();
            let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                crate::appearance::UI_FONT,
                16.into(),
                Some("tiny-skia"),
            ))
            .unwrap();
            let mut card = palette.card(true, false);
            let mut tree = Tree::new(&card);
            let _ = card.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &Limits::new(
                    iced::Size::ZERO,
                    iced::Size::new(1220.0, 800.0),
                ),
            );
            let mut found = Vec::new();
            texts(&tree, &mut found);
            let font = found
                .iter()
                .find_map(|(content, font)| (content == &heading).then_some(*font))
                .unwrap_or_else(|| {
                    panic!("the {heading} group heading was not rendered: {found:?}")
                });
            assert_eq!(font.family, crate::appearance::font().family);
            assert_eq!(font.weight, iced::font::Weight::Semibold);
        });
    }

    #[test]
    fn search_highlights_best_match_and_stable_groups_break_ties() {
        let mut palette = Commands::default();
        let _ = palette.open();
        assert_eq!(palette.selected_command(), Some(Command::NewSession));
        let _ = palette.update(Message::Query("  terminal  ".into()));
        assert_eq!(palette.selected_command(), Some(Command::Terminal));
        let visible = palette.visible();
        assert_eq!(visible[0].label, "Toggle terminal");
        assert_eq!(visible[1].label, "New terminal");
        let _ = palette.update(Message::Query("model".into()));
        assert_eq!(palette.selected_command(), Some(Command::Models));
        let _ = palette.update(Message::Query("model login".into()));
        assert_eq!(palette.selected_command(), Some(Command::Accounts));
        let _ = palette.update(Message::Query("model unavailable".into()));
        assert!(palette.selected_command().is_none());
    }
    #[test]
    fn arrows_wrap_and_enter_runs_exact_highlight_then_closes() {
        let mut palette = Commands::default();
        let _ = palette.open();
        let first = palette.selected_command();
        let _ = palette.update(Message::Previous);
        assert_eq!(palette.selected_command(), Some(Command::About));
        let _ = palette.update(Message::Next);
        assert_eq!(palette.selected_command(), first);
        let _ = palette.update(Message::Query("import".into()));
        assert_eq!(palette.selected_command(), Some(Command::Navigate(Screen::Import)));
        let (_, action) = palette.update(Message::Activate);
        assert_eq!(action, Some(Command::Navigate(Screen::Import)));
        assert!(!palette.is_open());
        let (_, action) = palette.update(Message::Activate);
        assert!(action.is_none());
    }
    #[test]
    fn unsupported_or_unavailable_actions_never_select_and_toggle_stays_open() {
        let mut palette = Commands::default();
        let _ = palette.open();
        let (_, action) = palette.update(Message::Choose(Command::Stop));
        assert!(action.is_none());
        assert!(palette.is_open());
        palette.set_context(Context {
            running: true,
            composer_has_text: true,
            queued: true,
            ..Context::default()
        });
        assert!(
            !palette
                .visible()
                .iter()
                .any(|item| item.command == Command::NewSession)
        );
        assert!(
            palette
                .visible()
                .iter()
                .any(|item| item.command == Command::Stop)
        );
        assert!(
            !palette
                .visible()
                .iter()
                .any(|item| item.command == Command::ResumeQueue)
        );
        let (_, action) = palette.update(Message::Choose(Command::Terminal));
        assert_eq!(action, Some(Command::Terminal));
        assert!(palette.is_open());
        let _ = palette.update(Message::Query("no matching command".into()));
        let _ = palette.update(Message::Next);
        let (_, action) = palette.update(Message::Activate);
        assert!(action.is_none());
        let _ = palette.update(Message::Close);
        assert!(!palette.is_open());
        let _ = palette.open();
        assert!(palette.query.is_empty());
        assert!(
            format!("{:?}", Message::Query("synthetic-secret".into()))
                .find("synthetic-secret")
                .is_none()
        );
    }
}
