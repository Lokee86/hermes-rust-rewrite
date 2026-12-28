//! Native keyboard-shortcut settings and dispatch, ported from clean official
//! Mercury 0284ce17: store/keybinds.ts, lib/keybinds/{actions,combo}.ts,
//! app/settings/keybind-settings.tsx, app/hooks/use-keybinds.ts and i18n/en.ts.
//! Only implemented native actions are registered. The reference is read-only.

use crate::i18n::tr;
use crate::appearance::text;
use crate::{Mercury, Message as AppMessage, commands, ui};
use iced::{
    Alignment, Border, Element, Fill, Padding, Task, keyboard,
    widget::{self, Space, button, column, container, row, scrollable, text_input},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    FocusComposer,
    Models,
    ApprovePending,
    DenyPending,
    NewTab, NextSession, PreviousSession, CloseTab, ReopenTab,
    NewSession,
    SearchSessions,
    PinSession,
    ArchiveSession,
    UndoArchive,
    OpenFolder,
    Palette,
    Settings,
    Capabilities,
    Artifacts,
    Sidebar,
    Review,
    Files,
    Terminal,
    NewTerminal,
    ToggleStatusbar,
    FlipPanes,
    Shortcuts,
    Hud,
    ZoomIn, ZoomOut, ZoomReset,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Composer,
    Approval,
    Session,
    Navigation,
    View,
}
impl Category {
    fn label(self) -> &'static str {
        match self {
            Self::Composer => tr("Composer"),
            Self::Approval => tr("Approval"),
            Self::Session => tr("Session"),
            Self::Navigation => tr("Navigation"),
            Self::View => tr("View"),
        }
    }
}
#[derive(Clone, Copy)]
struct Spec {
    action: Action,
    id: &'static str,
    label: &'static str,
    category: Category,
    defaults: &'static [&'static str],
}
macro_rules! spec {
    ($action:ident,$id:literal,$label:literal,$category:ident,$defaults:expr) => {
        Spec {
            action: Action::$action,
            id: $id,
            label: $label,
            category: Category::$category,
            defaults: $defaults,
        }
    };
}
const ACTIONS: &[Spec] = &[
    spec!(
        FocusComposer,
        "composer.focus",
        "Focus composer",
        Composer,
        &["/", "enter"]
    ),
    spec!(
        Models,
        "composer.modelPicker",
        "Open model picker",
        Composer,
        &["mod+shift+m"]
    ),
    spec!(NewTab,"session.newTab","New tab",Session,&["mod+t"]),
    spec!(NextSession,"session.next","Next session tab",Session,&["ctrl+tab","ctrl+pagedown"]),
    spec!(PreviousSession,"session.prev","Previous session tab",Session,&["ctrl+shift+tab","ctrl+pageup"]),
    spec!(CloseTab,"view.closeTab","Close tab",View,&["mod+w"]),
    spec!(ReopenTab,"view.reopenTab","Reopen closed tab",View,&["mod+shift+t"]),
    spec!(
        NewSession,
        "session.new",
        "New session",
        Session,
        &["mod+n"]
    ),
    spec!(
        SearchSessions,
        "session.focusSearch",
        "Search sessions",
        Session,
        &["mod+shift+f"]
    ),
    spec!(
        PinSession,
        "session.togglePin",
        "Pin / unpin current session",
        Session,
        &[]
    ),
    spec!(
        ArchiveSession,
        "session.archive",
        "Archive current session",
        Session,
        &[]
    ),
    spec!(UndoArchive, "session.undoArchive", "Undo archive", Session, &["mod+z"]),
    spec!(
        OpenFolder,
        "workspace.openFolder",
        "Open folder as project",
        Session,
        &["mod+o"]
    ),
    spec!(
        Palette,
        "nav.commandPalette",
        "Open command palette",
        Navigation,
        &["mod+k", "mod+p"]
    ),
    spec!(
        Settings,
        "nav.settings",
        "Open settings",
        Navigation,
        &["mod+,"]
    ),
    spec!(
        Capabilities,
        "nav.capabilities",
        "Open skills",
        Navigation,
        &[]
    ),
    spec!(
        Artifacts,
        "nav.artifacts",
        "Open artifacts",
        Navigation,
        &[]
    ),
    spec!(
        Sidebar,
        "view.toggleSidebar",
        "Toggle sessions sidebar",
        View,
        &["mod+b"]
    ),
    spec!(
        Review,
        "view.toggleReview",
        "Toggle review pane",
        View,
        &["mod+g"]
    ),
    spec!(Files, "view.showFiles", "Show file browser", View, &[]),
    spec!(
        Terminal,
        "view.showTerminal",
        "Toggle terminal",
        View,
        &["ctrl+`"]
    ),
    spec!(
        NewTerminal,
        "view.newTerminal",
        "New terminal",
        View,
        &["ctrl+shift+`"]
    ),
    spec!(ToggleStatusbar, "view.toggleStatusbar", "Toggle status bar", View, &["mod+shift+s"]),
    spec!(Hud, "view.toggleHud", "Toggle HUD mode", View, &["mod+shift+h"]),
    spec!(
        FlipPanes,
        "view.flipPanes",
        "Swap sidebar sides",
        View,
        &["mod+\\"]
    ),
    spec!(
        Shortcuts,
        "keybinds.openPanel",
        "Open keyboard shortcuts",
        View,
        &["mod+/"]
    ),
    spec!(ZoomIn, "view.zoomIn", "Zoom in", View, &["mod+=", "mod+shift+="]),
    spec!(ZoomOut, "view.zoomOut", "Zoom out", View, &["mod+-"]),
    spec!(ZoomReset, "view.zoomReset", "Reset zoom", View, &["mod+0"]),
    // Existing custom shortcuts win collisions with new approval defaults.
    spec!(
        ApprovePending,
        "approval.allow",
        "Allow pending tool call",
        Approval,
        &["mod+alt+enter"]
    ),
    spec!(
        DenyPending,
        "approval.deny",
        "Deny pending tool call",
        Approval,
        &["mod+alt+backspace"]
    ),
];

#[derive(Clone)]
pub enum Message {
    Query(String),
    Begin(Action),
    Capture(keyboard::Event),
    Clear(Action),
    Reset(Action),
    ResetAll,
    ToggleCategory(Category),
}
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Query(_) => "ShortcutSearch",
            Self::Begin(_) => "ShortcutCapture",
            Self::Capture(_) => "ShortcutKey",
            Self::Clear(_) => "ShortcutCleared",
            Self::Reset(_) => "ShortcutReset",
            Self::ResetAll => "ShortcutsReset",
            Self::ToggleCategory(_) => "ShortcutCategory",
        })
    }
}

#[derive(Clone, Default)]
pub struct Bindings {
    overrides: BTreeMap<String, Vec<String>>,
}
impl Bindings {
    fn read(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(crate::tr_format!("Could not read keyboard shortcuts: {error}", "无法读取键盘快捷键。{error}", "無法讀取鍵盤快速鍵。{error}")),
        };
        if bytes.len() > 262144 {
            return Err(tr("The keyboard shortcut file is too large").into());
        }
        let Value::Object(values) = serde_json::from_slice::<Value>(&bytes)
            .map_err(|_| tr("Could not read keyboard shortcuts").to_owned())?
        else {
            return Err(tr("Could not read keyboard shortcuts").into());
        };
        let mut bindings = Self::default();
        for (id, value) in values {
            if let Some(values) = value.as_array() {
                bindings.overrides.insert(
                    id,
                    values.iter().filter_map(Value::as_str).filter(|s| s.len() <= 128)
                        .take(32).map(str::to_owned).collect(),
                );
            }
        }
        Ok(bindings)
    }

    pub fn combos(&self, action: Action) -> Vec<String> {
        let spec = spec_for(action);
        self.overrides
            .get(spec.id)
            .cloned()
            .unwrap_or_else(|| spec.defaults.iter().map(|s| (*s).into()).collect())
    }
    pub fn action_for_key(
        &self,
        key: &keyboard::Key,
        physical: keyboard::key::Physical,
        modifiers: keyboard::Modifiers,
        editable: bool,
    ) -> Option<Action> {
        let combo = combo_from_key(key, physical, modifiers)?;
        for spec in ACTIONS {
            if self
                .combos(spec.action)
                .iter()
                .any(|binding| canonicalize(binding) == combo)
            {
                // Same first-registration-wins index and editable-target safety.
                return if !editable || allowed_in_input(spec.action, &combo) {
                    Some(spec.action)
                } else {
                    None
                };
            }
        }
        None
    }
    pub fn action_for_event(&self, event: &keyboard::Event, editable: bool) -> Option<Action> {
        let keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        self.action_for_key(key, *physical_key, *modifiers, editable)
    }
}
#[derive(Default)]
pub struct State {
    bindings: Bindings,
    path: Option<PathBuf>,
    query: String,
    capture: Option<Action>,
    collapsed: BTreeSet<Category>,
    error: Option<String>,
}
impl State {
    pub fn load(root: &Path) -> Self {
        let mut state = Self {
            path: Some(root.join("desktop-keybinds.json")),
            ..Self::default()
        };
        let path = state.path.as_ref().expect("assigned path");
        match Bindings::read(path) {
            Ok(bindings) => state.bindings = bindings,
            Err(error) => state.error = Some(crate::tr_format!("{error}. Defaults are active.", "{error}。已启用默认设置。", "{error}。已啟用預設設定。")),
        }
        state
    }
    pub fn bindings(&self) -> &Bindings {
        &self.bindings
    }
    pub fn is_capturing(&self) -> bool {
        self.capture.is_some()
    }
    pub fn cancel_capture(&mut self) {
        self.capture = None;
    }
    pub fn combos(&self, action: Action) -> Vec<String> {
        self.bindings.combos(action)
    }
    pub(super) fn shortcut_label(&self, action: Action) -> Option<String> {
        self.combos(action).first().map(|combo| format_combo(combo))
    }

    pub fn palette_bindings(&self) -> Vec<(commands::Command, Vec<String>)> {
        use commands::Command;
        [
            (Command::NewSession, Action::NewSession),
            (Command::Settings, Action::Settings),
            (Command::Capabilities, Action::Capabilities),
            (Command::Artifacts, Action::Artifacts),
            (Command::OpenFolder, Action::OpenFolder),
            (Command::Models, Action::Models),
            (Command::Decide(true), Action::ApprovePending),
            (Command::Decide(false), Action::DenyPending),
            (Command::ToggleSidebar, Action::Sidebar),
            (Command::ToggleStatusbar, Action::ToggleStatusbar),
            (Command::ToggleHud, Action::Hud),
            (Command::FlipPanes, Action::FlipPanes),
            (Command::Files, Action::Files),
            (Command::Review, Action::Review),
            (Command::Terminal, Action::Terminal),
            (Command::NewTerminal, Action::NewTerminal),
            (Command::Shortcuts, Action::Shortcuts),
        ]
        .into_iter()
        .map(|(command, action)| (command, self.combos(action)))
        .collect()
    }
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Query(query) => self.query = query,
            Message::Begin(action) => {
                self.error = None;
                self.capture = if self.capture == Some(action) {
                    None
                } else {
                    Some(action)
                };
                return widget::operation::focus("mercury-shortcut-capture");
            }
            Message::Capture(event) => {
                let Some(action) = self.capture else {
                    return Task::none();
                };
                let keyboard::Event::KeyPressed {
                    key,
                    physical_key,
                    modifiers,
                    ..
                } = event
                else {
                    return Task::none();
                };
                if key == keyboard::Key::Named(keyboard::key::Named::Escape) {
                    self.capture = None;
                } else if matches!(
                    key,
                    keyboard::Key::Named(
                        keyboard::key::Named::Backspace | keyboard::key::Named::Delete
                    )
                ) {
                    self.capture = None;
                    self.set(action, vec![]);
                } else if let Some(combo) = combo_from_key(&key, physical_key, modifiers) {
                    self.capture = None;
                    self.set(action, vec![combo]);
                }
            }
            Message::Clear(action) => self.set(action, vec![]),
            Message::Reset(action) => {
                self.commit(|next| { next.overrides.remove(spec_for(action).id); });
            }
            Message::ResetAll => {
                self.capture = None;
                self.commit(|next| {
                    next.overrides.retain(|id, _| !ACTIONS.iter().any(|spec| spec.id == id));
                });
            }
            Message::ToggleCategory(category) => {
                if !self.collapsed.remove(&category) {
                    self.collapsed.insert(category);
                }
            }
        }
        Task::none()
    }
    fn set(&mut self, action: Action, combos: Vec<String>) {
        let spec = spec_for(action);
        self.commit(|next| {
            if combos == spec.defaults.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>() {
                next.overrides.remove(spec.id);
            } else {
                next.overrides.insert(spec.id.into(), combos);
            }
        });
    }
    fn commit(&mut self, change: impl FnOnce(&mut Bindings)) {
        let result = (|| -> Result<Bindings, String> {
            let path = self
                .path
                .as_ref()
                .ok_or(tr("Open the native library before saving shortcuts"))?;
            let parent = path.parent().ok_or(tr("Missing shortcut directory"))?;
            // The lock survives atomic replacement of the settings file.
            let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
                .open(parent.join("desktop-keybinds.lock")).map_err(|e| e.to_string())?;
            fs2::FileExt::lock_exclusive(&lock).map_err(|e| e.to_string())?;
            let mut next = Bindings::read(path)?;
            change(&mut next);
            let mut file = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
            serde_json::to_writer_pretty(&mut file, &next.overrides).map_err(|e| e.to_string())?;
            file.write_all(b"\n").map_err(|e| e.to_string())?;
            file.as_file().sync_all().map_err(|e| e.to_string())?;
            file.persist(path).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            fs::File::open(parent)
                .and_then(|file| file.sync_all())
                .map_err(|e| e.to_string())?;
            Ok(next)
        })();
        match result {
            Ok(next) => {
                self.bindings = next;
                self.error = None;
            }
            Err(error) => self.error = Some(crate::tr_format!("Could not save keyboard shortcuts: {error}", "无法保存键盘快捷键。{error}", "無法儲存鍵盤快速鍵。{error}")),
        }
    }
    fn conflict(&self, action: Action) -> Option<&'static str> {
        let mine = self.combos(action);
        ACTIONS
            .iter()
            .find(|other| {
                other.action != action
                    && self.combos(other.action).iter().any(|combo| {
                        mine.iter()
                            .any(|own| canonicalize(own) == canonicalize(combo))
                    })
            })
            .map(|spec| tr(spec.label))
    }
}
fn spec_for(action: Action) -> &'static Spec {
    ACTIONS
        .iter()
        .find(|spec| spec.action == action)
        .expect("registered native action")
}

/// Original combo.ts platform fold: literal Control stays distinct on macOS.
pub fn canonicalize(combo: &str) -> String {
    combo
        .split('+')
        .map(|part| {
            if part == "ctrl" && !cfg!(target_os = "macos") {
                "mod"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}
pub fn combo_from_key(
    key: &keyboard::Key,
    physical: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> Option<String> {
    use keyboard::{
        Key,
        key::{Code, Named, Physical},
    };
    if matches!(
        key,
        Key::Named(
            Named::Process
                | Named::Alt
                | Named::AltGraph
                | Named::Control
                | Named::Meta
                | Named::Super
                | Named::Shift
        )
    ) {
        return None;
    }
    let physical_base = || -> Option<String> {
        let Physical::Code(code) = physical else {
            return None;
        };
        let name = format!("{code:?}");
        if let Some(value) = name.strip_prefix("Key").filter(|s| s.len() == 1) {
            return Some(value.to_lowercase());
        }
        if let Some(value) = name
            .strip_prefix("Digit")
            .or_else(|| name.strip_prefix("Numpad"))
            .filter(|s| s.len() == 1 && s.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(value.into());
        }
        if name.starts_with('F') && name[1..].bytes().all(|b| b.is_ascii_digit()) {
            return Some(name.to_lowercase());
        }
        Some(
            match code {
                Code::Backquote => "`",
                Code::Backslash => "\\",
                Code::BracketLeft => "[",
                Code::BracketRight => "]",
                Code::Comma => ",",
                Code::Equal => "=",
                Code::Minus => "-",
                Code::Period => ".",
                Code::Quote => "'",
                Code::Semicolon => ";",
                Code::Slash => "/",
                Code::Space => "space",
                Code::Enter | Code::NumpadEnter => "enter",
                Code::Escape => "escape",
                Code::Backspace => "backspace",
                Code::Delete => "delete",
                Code::CapsLock => "capslock",
                Code::Tab => "tab",
                Code::PageUp => "pageup",
                Code::PageDown => "pagedown",
                Code::ArrowUp => "up",
                Code::ArrowDown => "down",
                Code::ArrowLeft => "left",
                Code::ArrowRight => "right",
                _ => return None,
            }
            .into(),
        )
    };
    let base = match key.as_ref() {
        Key::Character(value)
            if value.len() == 1 && value.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            Some(value.to_ascii_lowercase())
        }
        Key::Character(value)
            if !modifiers.shift() && value.len() == 1 && "`\\[]=-.,';/".contains(value) =>
        {
            Some(value.into())
        }
        Key::Named(named) => Some(
            match named {
                Named::Enter => "enter",
                Named::Escape => "escape",
                Named::Backspace => "backspace",
                Named::Delete => "delete",
                Named::Tab => "tab",
                Named::Space => "space",
                Named::ArrowUp => "up",
                Named::ArrowDown => "down",
                Named::ArrowLeft => "left",
                Named::ArrowRight => "right",
                Named::Home => "home",
                Named::End => "end",
                Named::PageUp => "pageup",
                Named::PageDown => "pagedown",
                _ => return physical_base().map(|base| with_modifiers(&base, modifiers)),
            }
            .into(),
        ),
        _ => physical_base(),
    }?;
    Some(with_modifiers(&base, modifiers))
}
fn with_modifiers(base: &str, modifiers: keyboard::Modifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.logo() || (!cfg!(target_os = "macos") && modifiers.control()) {
        parts.push("mod");
    }
    if cfg!(target_os = "macos") && modifiers.control() {
        parts.push("ctrl");
    }
    if modifiers.alt() {
        parts.push("alt");
    }
    if modifiers.shift() {
        parts.push("shift");
    }
    parts.push(base);
    parts.join("+")
}
fn allowed_in_input(action: Action, combo: &str) -> bool {
    if action == Action::UndoArchive {
        return false;
    }
    let mut parts = combo.split('+').collect::<Vec<_>>();
    let Some(base) = parts.pop() else {
        return false;
    };
    if base.is_empty() || matches!(base, "mod" | "ctrl") {
        return false;
    }
    let primary = parts.contains(&"mod") || parts.contains(&"ctrl");
    if matches!(
        base,
        "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown"
    ) && !(primary && parts.contains(&"alt"))
    {
        return false;
    }
    combo.starts_with("mod+")
        || combo.starts_with("ctrl+")
        || matches!(action, Action::Models | Action::Shortcuts | Action::Palette)
}
pub fn format_combo(combo: &str) -> String {
    let macos = cfg!(target_os = "macos");
    let mut parts = combo.split('+').collect::<Vec<_>>();
    if macos && parts.starts_with(&["mod", "ctrl"]) {
        parts.swap(0, 1);
    }
    parts
        .into_iter()
        .map(|part| {
            let label = match (part, macos) {
                ("mod", true) => "⌘",
                ("ctrl", true) => "⌃",
                ("alt", true) => "⌥",
                ("shift", true) => "⇧",
                ("enter", true) => "↵",
                ("backspace", true) => "⌫",
                ("tab", true) => "⇥",
                ("up", true) => "↑",
                ("down", true) => "↓",
                ("left", true) => "←",
                ("right", true) => "→",
                ("mod" | "ctrl", false) => "Ctrl",
                ("alt", false) => "Alt",
                ("shift", false) => "Shift",
                ("enter", false) => "Enter",
                ("backspace", false) => "Backspace",
                ("tab", false) => "Tab",
                ("up", false) => "Up",
                ("down", false) => "Down",
                ("left", false) => "Left",
                ("right", false) => "Right",
                ("escape", _) => "Esc",
                ("delete", _) => "Del",
                ("space", _) => "Space",
                ("home", _) => "Home",
                ("end", _) => "End",
                ("pageup", _) => "PgUp",
                ("pagedown", _) => "PgDn",
                (other, _) if other.len() == 1 || other.starts_with('f') => {
                    return other.to_uppercase();
                }
                (other, _) => other,
            };
            label.to_owned()
        })
        .collect::<Vec<_>>()
        .join(if macos { "" } else { "+" })
}

#[cfg(test)]
#[test]
fn non_latin_layouts_follow_the_physical_w_key_and_ime_composition_is_never_a_chord() {
    use keyboard::key::{Code, NativeCode, Physical};
    let combo = |key: keyboard::Key, physical| combo_from_key(&key, physical, keyboard::Modifiers::COMMAND);
    let code_w = Physical::Code(Code::KeyW);
    assert_eq!(combo(keyboard::Key::Character("w".into()), code_w), Some("mod+w".into()));
    assert_eq!(combo(keyboard::Key::Character("ц".into()), code_w), Some("mod+w".into()), "a Cyrillic layout falls back to KeyW");
    assert_eq!(combo(keyboard::Key::Named(keyboard::key::Named::Process), code_w), None, "IME composition keystrokes are never chords");
    assert_eq!(combo(keyboard::Key::Character("w".into()), Physical::Unidentified(NativeCode::Unidentified)), Some("mod+w".into()));
}

#[cfg(test)]
#[test]
fn shortcut_labels_use_platform_key_names() {
    if cfg!(target_os = "macos") {
        assert_eq!(format_combo("mod+enter"), "⌘↵");
        assert_eq!(format_combo("ctrl+shift+tab"), "⌃⇧⇥");
    } else {
        assert_eq!(format_combo("mod+enter"), "Ctrl+Enter");
        assert_eq!(format_combo("ctrl+shift+tab"), "Ctrl+Shift+Tab");
        assert_eq!(format_combo("alt+backspace"), "Alt+Backspace");
    }
}

#[cfg(test)]
#[test]
fn shortcut_search_matches_chinese_english_and_action_ids_but_displays_the_local_label() {
    use crate::i18n::{Language, activate};
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.shortcuts.set(Action::Settings, Vec::new());
        for (language, local, expected, send) in [
            (Language::Simplified, "设置", "打开设置", "发送消息"),
            (Language::Traditional, "設定", "開啟設定", "傳送訊息"),
        ] {
            activate(Some(language));
            assert_eq!(Category::Approval.label(), if language == Language::Simplified { "审批" } else { "核准" });
            for query in [local, "OPEN SETTINGS", "nav.settings"] {
                let _ = app.shortcuts.update(Message::Query(query.into()));
                let labels = element_texts(view(&app));
                assert!(labels.iter().any(|label| label == expected), "{query}: {labels:?}");
                assert!(labels.iter().any(|label| label == local));
                assert!(!labels.iter().any(|label| label == tr("Focus composer")));
                assert!(!labels.iter().any(|label| label == send));
            }
            for query in [send, "send message"] {
                let _ = app.shortcuts.update(Message::Query(query.into()));
                assert!(element_texts(view(&app)).iter().any(|label| label == send));
            }
        }
    });
}

pub fn view(app: &Mercury) -> Element<'_, AppMessage> {
    let state = &app.shortcuts;
    let p = ui::palette(app.dark);
    let hint = if let Some(opener) = state.shortcut_label(Action::Shortcuts) {
        // Only the shortcut itself is set in the key-symbol face.
        row![
            text(tr("Click a shortcut to rebind it · ")).size(11).color(p.muted),
            text(opener).size(11).color(p.muted),
            text(tr(" reopens this panel.")).size(11).color(p.muted),
        ]
    } else {
        row![text(tr("Click a shortcut to rebind it.")).size(11).color(p.muted)]
    };
    let header = row![
        hint.align_y(Alignment::Center),
        Space::new().width(Fill),
        button(text(tr("Reset all")).size(12))
            .on_press(AppMessage::Shortcuts(Message::ResetAll))
            .style(button::text)
    ]
    .align_y(Alignment::Center);
    let search = text_input(tr("Search shortcuts…"), &state.query)
        .on_input(|query| AppMessage::Shortcuts(Message::Query(query)))
        .size(13)
        .padding(8);
    let query = state.query.to_lowercase();
    let searching = !query.trim().is_empty();
    let mut body = column![header, search].spacing(14);
    if let Some(error) = &state.error {
        body = body.push(
            text(error)
                .size(12)
                .color(iced::Color::from_rgb8(190, 65, 65)),
        );
    }
    for category in [
        Category::Composer,
        Category::Approval,
        Category::Session,
        Category::Navigation,
        Category::View,
    ] {
        let specs = ACTIONS
            .iter()
            .filter(|spec| {
                spec.category == category
                    && spec.action != Action::Shortcuts
                    && (!searching
                        || tr(spec.label).to_lowercase().contains(&query)
                        || spec.label.to_lowercase().contains(&query)
                        || spec.id.contains(&query))
            })
            .collect::<Vec<_>>();
        if specs.is_empty() {
            continue;
        }
        let expanded = searching || !state.collapsed.contains(&category);
        if !searching {
            body = body.push(
                button(
                    row![
                        ui::icon(if expanded { "chevron-down" } else { "chevron-right" }, 12, p.muted),
                        text(category.label().to_uppercase())
                            .size(10)
                            .color(p.muted)
                    ]
                    .spacing(7),
                )
                .on_press(AppMessage::Shortcuts(Message::ToggleCategory(category)))
                .padding([4, 0])
                .style(button::text),
            );
        }
        if !expanded {
            continue;
        }
        for spec in specs {
            let combos = state.combos(spec.action);
            let capturing = state.capture == Some(spec.action);
            let defaults = spec
                .defaults
                .iter()
                .map(|s| (*s).into())
                .collect::<Vec<String>>();
            let is_default = combos == defaults;
            let label = if capturing {
                tr("Press a key…").into()
            } else if combos.is_empty() {
                tr("set").into()
            } else {
                combos
                    .iter()
                    .map(|combo| format_combo(combo))
                    .collect::<Vec<_>>()
                    .join("  ")
            };
            let shortcut = button(text(label).size(12))
                .on_press(AppMessage::Shortcuts(Message::Begin(spec.action)))
                .padding([4, 8])
                .style(move |_, status| button::Style {
                    background: Some(if capturing { p.secondary } else { p.card }.into()),
                    text_color: if capturing { p.accent } else { p.foreground },
                    border: Border {
                        radius: 5.0.into(),
                        width: 1.0,
                        color: if capturing { p.accent } else { p.border },
                    },
                    ..button::text(&ui::theme_for(app.dark), status)
                });
            let mut line = row![text(tr(spec.label)).size(13), Space::new().width(Fill)];
            if let Some(conflict) = state.conflict(spec.action) {
                line = line.push(
                    text(crate::tr_format!("Also bound to “{conflict}”", "也绑定到“{conflict}”", "也繫結到「{conflict}」"))
                        .size(10)
                        .color(p.muted),
                );
            }
            line = line.push(shortcut);
            if is_default && !combos.is_empty() {
                line = line.push(
                    button(text(tr("Clear")).size(11))
                        .on_press(AppMessage::Shortcuts(Message::Clear(spec.action)))
                        .style(button::text),
                );
            } else if !is_default {
                line = line.push(
                    button(text(tr("Reset to default")).size(11))
                        .on_press(AppMessage::Shortcuts(Message::Reset(spec.action)))
                        .style(button::text),
                );
            } else {
                line = line.push(Space::new().width(40));
            }
            body =
                body.push(container(line.spacing(10).align_y(Alignment::Center)).padding([4, 8]));
        }
    }
    let readonly = [
        ("Send message", "enter"),
        ("Insert newline", "shift+enter"),
        ("Queue message", "mod+enter"),
        ("Send next queued turn", "mod+shift+k"),
        ("Close popover · cancel run", "escape"),
    ];
    let rows = readonly
        .into_iter()
        .filter(|(label, _)| !searching || [*label, tr(label)].iter().any(|s| s.to_lowercase().contains(&query)))
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        body = body.push(text(tr("COMPOSER · FIXED")).size(10).color(p.muted));
        for (label, combo) in rows {
            body = body.push(
                container(
                    row![
                        text(tr(label)).size(13).color(p.muted),
                        Space::new().width(Fill),
                        text(format_combo(combo)).size(12).color(p.muted)
                    ]
                    .spacing(10),
                )
                .padding([4, 8]),
            );
        }
    }
    container(scrollable(body.padding(Padding {
        top: 24.0,
        right: 28.0,
        bottom: 28.0,
        left: 28.0,
    })))
    .width(Fill)
    .height(Fill)
    .into()
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn separate_windows_merge_shortcut_edits_and_resets() {
        let root = tempfile::tempdir().unwrap();
        let mut first = State::load(root.path());
        let mut second = State::load(root.path());
        first.set(Action::Models, vec!["f8".into()]);
        second.set(Action::Sidebar, vec!["f9".into()]);
        let saved = State::load(root.path());
        assert_eq!(saved.combos(Action::Models), vec!["f8"]);
        assert_eq!(saved.combos(Action::Sidebar), vec!["f9"]);
        assert_eq!(second.combos(Action::Models), vec!["f8"]);
        assert!(first.error.is_none() && second.error.is_none());

        let _ = first.update(Message::Reset(Action::Sidebar));
        assert_eq!(State::load(root.path()).combos(Action::Sidebar), vec!["mod+b"]);
        first.set(Action::Terminal, vec!["f7".into()]);
        let _ = second.update(Message::Reset(Action::Models));
        let saved = State::load(root.path());
        assert_eq!(saved.combos(Action::Models), vec!["mod+shift+m"]);
        assert_eq!(saved.combos(Action::Terminal), vec!["f7"]);

        let _ = first.update(Message::Clear(Action::Sidebar));
        second.set(Action::Models, vec!["f6".into()]);
        let saved = State::load(root.path());
        assert!(saved.combos(Action::Sidebar).is_empty());
        assert_eq!(saved.combos(Action::Models), vec!["f6"]);
        first.set(Action::Models, vec!["mod+shift+m".into()]);
        let saved = State::load(root.path());
        assert_eq!(saved.combos(Action::Models), vec!["mod+shift+m"]);
        assert!(saved.combos(Action::Sidebar).is_empty());
    }

    #[test]
    fn reset_all_clears_other_windows_overrides_and_preserves_unknown_actions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("desktop-keybinds.json");
        fs::write(&path, r#"{"future.action":["f12"]}"#).unwrap();
        let mut stale = State::load(root.path());
        let mut writer = State::load(root.path());
        writer.set(Action::Models, vec!["f8".into()]);
        writer.set(Action::Sidebar, vec!["f9".into()]);
        stale.capture = Some(Action::Models);
        let _ = stale.update(Message::ResetAll);
        assert!(!stale.is_capturing());
        assert!(stale.error.is_none());
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"future.action":["f12"]}));
        assert_eq!(stale.combos(Action::Models), vec!["mod+shift+m"]);

        writer.set(Action::Terminal, vec!["f7".into()]);
        let saved = State::load(root.path());
        assert_eq!(saved.combos(Action::Models), vec!["mod+shift+m"]);
        assert_eq!(saved.combos(Action::Sidebar), vec!["mod+b"]);
        assert_eq!(saved.combos(Action::Terminal), vec!["f7"]);
        assert_eq!(saved.bindings.overrides["future.action"], vec!["f12"]);
    }

    #[test]
    fn concurrent_shortcut_writers_keep_each_actions_edit() {
        let root = tempfile::tempdir().unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));
        std::thread::scope(|scope| {
            for (action, combo) in [(Action::Models, "f8"), (Action::Sidebar, "f9"), (Action::Terminal, "f7")] {
                let start = start.clone();
                let root = root.path();
                scope.spawn(move || {
                    let mut state = State::load(root);
                    start.wait();
                    state.set(action, vec![combo.into()]);
                    assert!(state.error.is_none());
                });
            }
        });
        let saved = State::load(root.path());
        assert_eq!(saved.combos(Action::Models), vec!["f8"]);
        assert_eq!(saved.combos(Action::Sidebar), vec!["f9"]);
        assert_eq!(saved.combos(Action::Terminal), vec!["f7"]);
    }

    #[test]
    fn an_unreadable_newer_shortcut_file_is_not_replaced_by_a_cached_copy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("desktop-keybinds.json");
        let mut state = State::load(root.path());
        state.set(Action::Models, vec!["f8".into()]);
        fs::write(&path, b"{unfinished").unwrap();
        state.set(Action::Sidebar, vec!["f9".into()]);
        assert!(state.error.as_deref().is_some_and(|error| error.contains("Could not save keyboard shortcuts")));
        assert_eq!(state.combos(Action::Models), vec!["f8"]);
        assert_eq!(state.combos(Action::Sidebar), vec!["mod+b"]);
        assert_eq!(fs::read(&path).unwrap(), b"{unfinished");
    }

    #[test]
    fn shortcut_read_accepts_the_limit_and_preserves_io_errors() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("desktop-keybinds.json");
        assert!(Bindings::read(&path).unwrap().overrides.is_empty());
        assert!(Bindings::read(root.path()).is_err());
        let mut bytes = b"{}".to_vec();
        bytes.resize(262144, b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(Bindings::read(&path).is_ok());
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            Bindings::read(&path).err().as_deref(),
            Some("The keyboard shortcut file is too large")
        );
    }

    #[test]
    fn invalid_or_oversized_shortcut_files_keep_defaults_and_reject_edits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("desktop-keybinds.json");
        for bytes in [b"[]".to_vec(), vec![b' '; 262145]] {
            fs::write(&path, &bytes).unwrap();
            let mut state = State::load(root.path());
            assert_eq!(state.combos(Action::Models), vec!["mod+shift+m"]);
            assert!(state.error.as_deref().is_some_and(|error| error.contains("Defaults are active")));
            state.set(Action::Models, vec!["f8".into()]);
            assert!(state.error.is_some());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
}

#[cfg(test)]
#[test]
fn zoom_shortcuts_step_the_ui_scale_and_stop_at_both_ends() {
    use crate::interaction_tests::isolated_ui_test;
    use iced::keyboard::{Key, Location, Modifiers, key::{Code, Physical}};
    let press = |character: &str, code: Code, modifiers: Modifiers| keyboard::Event::KeyPressed {
        key: Key::Character(character.into()),
        modified_key: Key::Character(character.into()),
        physical_key: Physical::Code(code),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let bindings = Bindings::default();
    for (event, action) in [
        (press("=", Code::Equal, Modifiers::COMMAND), Action::ZoomIn),
        (press("+", Code::Equal, Modifiers::COMMAND | Modifiers::SHIFT), Action::ZoomIn),
        (press("-", Code::Minus, Modifiers::COMMAND), Action::ZoomOut),
        (press("0", Code::Digit0, Modifiers::COMMAND), Action::ZoomReset),
    ] {
        assert_eq!(bindings.action_for_event(&event, true), Some(action), "{event:?}");
    }
    for character in ["=", "-", "0"] {
        let code = match character {
            "=" => Code::Equal,
            "-" => Code::Minus,
            _ => Code::Digit0,
        };
        assert_eq!(
            bindings.action_for_event(&press(character, code, Modifiers::empty()), true),
            None,
            "a plain {character} stays with the composer"
        );
    }
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let window = iced::window::Id::unique();
        let _ = app.update(AppMessage::Appearance(crate::appearance::Action::UiScale(90)));
        let _ = app.dispatch_keyboard(press("=", Code::Equal, Modifiers::COMMAND), iced::event::Status::Captured, window);
        assert_eq!(app.appearance.preferences.ui_scale, 100);
        let _ = app.dispatch_keyboard(press("+", Code::Equal, Modifiers::COMMAND | Modifiers::SHIFT), iced::event::Status::Captured, window);
        assert_eq!(app.appearance.preferences.ui_scale, 110);
        let _ = app.dispatch_keyboard(press("=", Code::Equal, Modifiers::COMMAND), iced::event::Status::Captured, window);
        let _ = app.dispatch_keyboard(press("=", Code::Equal, Modifiers::COMMAND), iced::event::Status::Captured, window);
        assert_eq!(app.appearance.preferences.ui_scale, 150);
        let _ = app.dispatch_keyboard(press("-", Code::Minus, Modifiers::COMMAND), iced::event::Status::Captured, window);
        assert_eq!(app.appearance.preferences.ui_scale, 125, "zoom out steps down from 150");
        let _ = app.dispatch_keyboard(press("0", Code::Digit0, Modifiers::COMMAND), iced::event::Status::Captured, window);
        assert_eq!(app.appearance.preferences.ui_scale, 100, "reset returns to 100% from a larger scale");
        // A shortcut bound to a bare key keeps working beside the composer and stays with a field that has focus.
        app.shortcuts.set(Action::Hud, vec!["f8".into()]);
        let f8 = keyboard::Event::KeyPressed {
            key: Key::Named(keyboard::key::Named::F8),
            modified_key: Key::Named(keyboard::key::Named::F8),
            physical_key: Physical::Code(Code::F8),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        };
        let _ = app.dispatch_keyboard(f8.clone(), iced::event::Status::Captured, window);
        assert!(!app.hud.on, "a bare key typed in a focused field stays with the field");
        let _ = app.dispatch_keyboard(f8, iced::event::Status::Ignored, window);
        assert!(app.hud.on, "the same key outside a text field keeps its shortcut");
    });
}

#[cfg(test)]
#[test]
fn approval_shortcuts_are_listed_and_keep_composer_bindings_free() {
    use iced::keyboard::{Key, Location, Modifiers, key::{Code, Named, Physical}};
    let press = |named: Named, code: Code, modifiers: Modifiers| keyboard::Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: Physical::Code(code),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let bindings = Bindings::default();
    let approve = press(Named::Enter, Code::Enter, Modifiers::COMMAND | Modifiers::ALT);
    let deny = press(Named::Backspace, Code::Backspace, Modifiers::COMMAND | Modifiers::ALT);
    assert_eq!(bindings.action_for_event(&approve, true), Some(Action::ApprovePending));
    assert_eq!(bindings.action_for_event(&deny, true), Some(Action::DenyPending));
    for action in [Action::ApprovePending, Action::DenyPending] {
        assert!(ACTIONS.iter().any(|spec| spec.action == action && spec.category == Category::Approval));
    }
    let palette = State::default().palette_bindings();
    assert!(palette.contains(&(commands::Command::Decide(true), vec!["mod+alt+enter".into()])));
    assert!(palette.contains(&(commands::Command::Decide(false), vec!["mod+alt+backspace".into()])));
    let mut custom = bindings.clone();
    custom.overrides.insert(spec_for(Action::ZoomReset).id.into(), vec!["mod+alt+enter".into()]);
    assert_eq!(custom.action_for_event(&approve, true), Some(Action::ZoomReset));
    // The composer keeps its own queue and resume chords.
    assert_eq!(bindings.action_for_event(&press(Named::Enter, Code::Enter, Modifiers::COMMAND), true), None);
    assert_eq!(bindings.action_for_event(&press(Named::Enter, Code::Enter, Modifiers::COMMAND | Modifiers::SHIFT), true), None);
}
