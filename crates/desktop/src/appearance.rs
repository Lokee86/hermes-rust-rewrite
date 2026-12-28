//! Functional native Appearance settings, derived from stock 0284ce17
//! appearance-settings.tsx, chat-font.ts and chat-text-scale.ts. The palette
//! asset is the stock shared theme table, exported without hand-edited colors.
use super::{Mercury, Message, ui};
use crate::i18n::{self, Language, tr};
use iced::{
    Alignment, Border, Color, Element, Fill, Font, Task,
    widget::{
        self, Space, button, column, combo_box, container, responsive, row, rule, scrollable,
        text_input,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use unicode_segmentation::UnicodeSegmentation;

pub(super) const MONO_FONT_BYTES: &[u8] =
    include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
const TEXT_SCALES: [u16; 6] = [90, 100, 110, 125, 150, 175];
const UI_SCALES: [u16; 6] = [90, 100, 110, 125, 150, 175];
const FONT_SUGGESTIONS: [&str; 9] = [
    "OpenDyslexic",
    "Atkinson Hyperlegible",
    "Lexend",
    "Inter",
    "IBM Plex Sans",
    "Source Sans 3",
    "Noto Sans",
    "Segoe UI",
    "SF Pro Text",
];
static ACTIVE_THEME: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_SCALE: AtomicUsize = AtomicUsize::new(110);
static APP_FONT: OnceLock<Mutex<Font>> = OnceLock::new();
/// The redesign's UI face (--dt-font-sans): Mona Sans, bundled as static weights.
pub(super) const UI_FONT: Font = Font::with_name("Mona Sans");
/// The redesign's display face (--portal-font-display): Oswald Light, for page titles.
pub(super) const DISPLAY_FONT: Font = Font { family: iced::font::Family::Name("Oswald"), weight: iced::font::Weight::Light, ..Font::DEFAULT };
pub(super) const UI_FONT_FILES: [&[u8]; 4] = [include_bytes!("../assets/fonts/MonaSans-Regular.ttf"), include_bytes!("../assets/fonts/MonaSans-Medium.ttf"),
    include_bytes!("../assets/fonts/MonaSans-SemiBold.ttf"), include_bytes!("../assets/fonts/Oswald-Light.ttf")];
static TERMINAL_FONT: OnceLock<Mutex<Font>> = OnceLock::new();

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    System,
    Light,
    Dark,
}
impl Mode {
    pub fn dark(self, system: bool) -> bool {
        match self {
            Self::System => system,
            Self::Light => false,
            Self::Dark => true,
        }
    }
}
impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::System => tr("System"),
            Self::Light => tr("Light"),
            Self::Dark => tr("Dark"),
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Skin {
    #[default]
    Nous,
    Github,
    Catppuccin,
    Everforest,
    Solarized,
    NousAlt,
    Midnight,
    Ember,
    Mono,
    Cyberpunk,
    Slate,
}
impl Skin {
    pub const ALL: [Self; 11] = [
        Self::Nous,
        Self::Github,
        Self::Catppuccin,
        Self::Everforest,
        Self::Solarized,
        Self::NousAlt,
        Self::Midnight,
        Self::Ember,
        Self::Mono,
        Self::Cyberpunk,
        Self::Slate,
    ];
    fn id(self) -> &'static str {
        match self {
            Self::Nous => "nous",
            Self::Github => "github",
            Self::Catppuccin => "catppuccin",
            Self::Everforest => "everforest",
            Self::Solarized => "solarized",
            Self::NousAlt => "nous-alt",
            Self::Midnight => "midnight",
            Self::Ember => "ember",
            Self::Mono => "mono",
            Self::Cyberpunk => "cyberpunk",
            Self::Slate => "slate",
        }
    }
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Nous => "Nous",
            Self::Github => "GitHub",
            Self::Catppuccin => "Catppuccin",
            Self::Everforest => "Everforest",
            Self::Solarized => "Solarized",
            Self::NousAlt => "Nous Alt",
            Self::Midnight => "Midnight",
            Self::Ember => "Ember",
            Self::Mono => "Mono",
            Self::Cyberpunk => "Cyberpunk",
            Self::Slate => "Slate",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct InterfaceLanguage(pub Option<Language>);

impl fmt::Display for InterfaceLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            None => tr("System default"),
            Some(Language::English) => "English",
            Some(Language::Simplified) => "简体中文",
            Some(Language::Traditional) => "繁體中文",
        })
    }
}

pub(super) fn language_choices() -> [InterfaceLanguage; 4] {
    use Language::*;
    [None, Some(English), Some(Simplified), Some(Traditional)].map(InterfaceLanguage)
}

pub(super) fn language_picker(app: &Mercury) -> Element<'_, Message> {
    widget::pick_list(language_choices(), Some(app.appearance.preferences.language), |language| {
        Message::Appearance(Action::Language(language))
    }).font(font()).text_size(13).padding([6, 10]).into()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(super) struct Preferences {
    pub language: InterfaceLanguage,
    pub mode: Mode,
    pub skin: Skin,
    pub font_family: String,
    pub terminal_font_family: String,
    pub chat_scale: u16,
    pub ui_scale: u16,
    pub reopen_last_chat: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: InterfaceLanguage::default(),
            mode: Mode::System,
            skin: Skin::Nous,
            font_family: String::new(),
            terminal_font_family: String::new(),
            chat_scale: 110,
            ui_scale: 100,
            reopen_last_chat: true,
        }
    }
}
impl Preferences {
    pub fn dark(&self, system: bool) -> bool {
        let background = palette_for(self.skin, self.mode.dark(system)).background;
        background.r * 0.2126 + background.g * 0.7152 + background.b * 0.0722 < 0.4
    }
}

/// Resolve the OS theme. KDE's portal can report no preference, or the wrong
/// value, while the session is still starting, so on KDE read the active color
/// scheme directly and fall back to the last mode the portal reported.
pub(super) fn system_dark(portal: bool) -> bool {
    kde_dark_mode().unwrap_or(portal)
}

/// Whether this process runs inside a KDE session.
pub(super) fn kde_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.to_ascii_lowercase().contains("kde"))
        || std::env::var_os("KDE_FULL_SESSION").is_some()
}

pub(super) fn kde_dark_mode() -> Option<bool> {
    if !kde_session() {
        return None;
    }

    let base = config_home()?;
    let contents = std::fs::read_to_string(base.join("kdeglobals")).ok()?;
    parse_kde_dark(&contents)
}

/// `$XDG_CONFIG_HOME` when it is an absolute path, otherwise `$HOME/.config`.
/// The XDG Base Directory specification treats empty and relative values as
/// unset, so they must not resolve against the launch directory.
fn config_home() -> Option<PathBuf> {
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|config| config.is_absolute())
    {
        return Some(config);
    }

    std::env::var_os("HOME").map(|home| Path::new(&home).join(".config"))
}

/// Read the active scheme from `kdeglobals`. `BackgroundNormal` is the
/// materialized window color; the scheme name covers files that omit it.
fn parse_kde_dark(contents: &str) -> Option<bool> {
    let mut section = "";
    let mut background = None;
    let mut scheme = None;

    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }

        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            section = name.trim();
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        if section.eq_ignore_ascii_case("Colors:Window") && key.eq_ignore_ascii_case("BackgroundNormal") {
            background = Some(value);
        } else if section.eq_ignore_ascii_case("General") && key.eq_ignore_ascii_case("ColorScheme") {
            scheme = Some(value);
        }
    }

    if let Some(dark) = background.and_then(parse_kde_color_dark) {
        return Some(dark);
    }

    let scheme = scheme?.to_ascii_lowercase();
    match scheme.as_str() {
        "breeze" | "breezeclassic" | "breezelight" => Some(false),
        _ if scheme.contains("dark") => Some(true),
        _ if scheme.contains("light") => Some(false),
        _ => None,
    }
}

fn parse_kde_color_dark(value: &str) -> Option<bool> {
    let value = value.trim();
    let (r, g, b) = if let Some(hex) = value.strip_prefix('#') {
        // `hex.len()` counts bytes, not characters, so a multibyte character can
        // put the fixed offsets off a char boundary. Require exactly six ASCII
        // hex digits before slicing.
        if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).ok().map(f32::from);
        (channel(0..2)?, channel(2..4)?, channel(4..6)?)
    } else {
        let mut channels = value.split(',').map(|part| part.trim().parse::<u8>().ok());
        (
            channels.next()?? as f32,
            channels.next()?? as f32,
            channels.next()?? as f32,
        )
    };

    Some((0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0 < 0.5)
}

#[derive(Clone)]
pub(super) enum Action {
    Language(InterfaceLanguage),
    Mode(Mode),
    Skin(Skin),
    Search(String),
    FontFamily(String),
    TerminalFont(String),
    ResetFont,
    ResetTerminalFont,
    ChatScale(u16),
    UiScale(u16),
    /// One step of the UI scale: `true` grows it, `false` shrinks it.
    Zoom(bool),
    ZoomReset,
    ReopenLastChat(bool),
    Persist(u64),
}
impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Appearance action")
    }
}

/// The offered UI scale one step larger or smaller than `current`, clamped at both ends.
/// A value that is not one of the offered steps moves to the nearest step in that direction.
fn zoom_step(current: u16, larger: bool) -> u16 {
    if larger {
        UI_SCALES.iter().copied().find(|value| *value > current).unwrap_or(UI_SCALES[UI_SCALES.len() - 1])
    } else {
        UI_SCALES.iter().copied().rev().find(|value| *value < current).unwrap_or(UI_SCALES[0])
    }
}

pub(super) struct State {
    pub preferences: Preferences,
    saved: Preferences,
    pub query: String,
    font_options: combo_box::State<String>,
    terminal_options: combo_box::State<String>,
    revision: u64,
}
impl Default for State {
    fn default() -> Self {
        let preferences = Preferences::default();
        Self {
            saved: preferences.clone(),
            preferences,
            query: String::new(),
            font_options: combo_box::State::new(
                FONT_SUGGESTIONS.into_iter().map(str::to_owned).collect(),
            ),
            terminal_options: combo_box::State::new(
                [
                    "JetBrains Mono",
                    "Menlo",
                    "Monaco",
                    "SF Mono",
                    "Cascadia Code",
                    "Consolas",
                    "MesloLGS NF",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ),
            revision: 0,
        }
    }
}
impl State {
    pub fn load(root: &Path) -> Self {
        let mut state = Self::default();
        if let Ok(bytes) = std::fs::read(root.join("appearance-preferences.json"))
            && let Ok(mut prefs) = serde_json::from_slice::<Preferences>(&bytes)
        {
            if !TEXT_SCALES.contains(&prefs.chat_scale) {
                prefs.chat_scale = 110;
            }
            if !UI_SCALES.contains(&prefs.ui_scale) {
                prefs.ui_scale = 100;
            }
            limit_family(&mut prefs.font_family);
            limit_family(&mut prefs.terminal_font_family);
            state.saved = prefs.clone();
            state.preferences = prefs;
        }
        state.activate();
        state
    }
    fn save(&mut self, root: &Path) -> Result<(), String> {
        let temp = root.join("appearance-preferences.tmp");
        std::fs::write(
            &temp,
            serde_json::to_vec_pretty(&self.preferences).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::rename(temp, root.join("appearance-preferences.json"))
            .map_err(|e| e.to_string())?;
        self.saved = self.preferences.clone();
        Ok(())
    }
    pub fn flush(&mut self, root: &Path) -> Result<(), String> {
        if self.preferences != self.saved {
            self.save(root)
        } else {
            Ok(())
        }
    }
    pub fn activate(&self) {
        i18n::activate(self.preferences.language.0);
        ACTIVE_THEME.store(
            Skin::ALL
                .iter()
                .position(|skin| *skin == self.preferences.skin)
                .unwrap_or(0),
            Ordering::Relaxed,
        );
        ACTIVE_SCALE.store(self.preferences.chat_scale.into(), Ordering::Relaxed);
        if let Ok(mut value) = APP_FONT.get_or_init(|| Mutex::new(UI_FONT)).lock() {
            *value = family(&self.preferences.font_family, UI_FONT);
        }
        if let Ok(mut value) = TERMINAL_FONT
            .get_or_init(|| Mutex::new(Font::with_name("JetBrains Mono")))
            .lock()
        {
            *value = family(
                &self.preferences.terminal_font_family,
                Font::with_name("JetBrains Mono"),
            );
        }
    }
    pub fn update(&mut self, action: Action, root: &Path) -> Result<Task<Action>, String> {
        let delayed = match action {
            Action::Search(query) => {
                self.query = query;
                return Ok(Task::none());
            }
            Action::Language(language) => {
                self.preferences.language = language;
                false
            }
            Action::Mode(mode) => {
                self.preferences.mode = mode;
                false
            }
            Action::Skin(skin) => {
                self.preferences.skin = skin;
                false
            }
            Action::FontFamily(value) => {
                if value.len() > 256 {
                    return Ok(Task::none());
                }
                self.preferences.font_family = value;
                true
            }
            Action::TerminalFont(value) => {
                if value.len() > 256 {
                    return Ok(Task::none());
                }
                self.preferences.terminal_font_family = value;
                true
            }
            Action::ResetFont => {
                self.preferences.font_family.clear();
                false
            }
            Action::ResetTerminalFont => {
                self.preferences.terminal_font_family.clear();
                false
            }
            Action::ChatScale(value) => {
                if TEXT_SCALES.contains(&value) {
                    self.preferences.chat_scale = value;
                }
                false
            }
            Action::UiScale(value) => {
                if UI_SCALES.contains(&value) {
                    self.preferences.ui_scale = value;
                }
                false
            }
            Action::Zoom(larger) => {
                self.preferences.ui_scale = zoom_step(self.preferences.ui_scale, larger);
                false
            }
            Action::ZoomReset => {
                self.preferences.ui_scale = 100;
                false
            }
            Action::ReopenLastChat(value) => {
                self.preferences.reopen_last_chat = value;
                false
            }
            Action::Persist(revision) => {
                if revision != self.revision {
                    return Ok(Task::none());
                }
                false
            }
        };
        self.activate();
        self.revision = self.revision.wrapping_add(1);
        if delayed {
            let revision = self.revision;
            return Ok(Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(550)).await;
                    revision
                },
                Action::Persist,
            ));
        }
        if let Err(error) = self.save(root) {
            self.preferences = self.saved.clone();
            self.activate();
            return Err(error);
        }
        Ok(Task::none())
    }
}

pub(super) fn font() -> Font {
    let selected = APP_FONT
        .get_or_init(|| Mutex::new(UI_FONT))
        .lock()
        .map(|font| *font)
        .unwrap_or(UI_FONT);
    if selected == UI_FONT {
        chinese_font(crate::i18n::language()).unwrap_or(selected)
    } else {
        selected
    }
}

// Cosmic Text picks Han glyphs by OS locale. A manual language choice may differ.
// Prefer a matching installed family, keeping Iced fallback for other systems.
fn chinese_font(language: crate::i18n::Language) -> Option<Font> {
    use crate::i18n::Language;
    use iced::advanced::graphics::text::{cosmic_text::fontdb, font_system};
    static SC: OnceLock<Option<Font>> = OnceLock::new();
    static TC: OnceLock<Option<Font>> = OnceLock::new();
    let (cached, names) = match language {
        Language::English => return None,
        Language::Simplified => (&SC, ["Microsoft YaHei UI", "PingFang SC", "Noto Sans CJK SC", "Noto Sans SC"]),
        Language::Traditional => (&TC, ["Microsoft JhengHei UI", "PingFang TC", "Noto Sans CJK TC", "Noto Sans TC"]),
    };
    *cached.get_or_init(|| {
        let mut fonts = font_system().write().ok()?;
        let db = fonts.raw().db();
        names.into_iter().find_map(|name| {
            db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(name)],
                ..Default::default()
            }).map(|_| Font::with_name(name))
        })
    })
}
pub(super) fn terminal_font() -> Font {
    TERMINAL_FONT
        .get_or_init(|| Mutex::new(Font::with_name("JetBrains Mono")))
        .lock()
        .map(|font| *font)
        .unwrap_or(Font::MONOSPACE)
}
pub(super) fn chat_size(base: f32) -> f32 {
    base * ACTIVE_SCALE.load(Ordering::Relaxed) as f32 / 100.0
}
pub(super) fn text<'a>(value: impl widget::text::IntoFragment<'a>) -> widget::Text<'a> {
    let value = value.into_fragment();
    // The UI typefaces have no keyboard symbols, and text that falls back from them draws a
    // wrong glyph. Labels with key symbols use a face that has every one of them: Menlo, on
    // every Mac (the only platform whose labels use them).
    // Emoji (a bot's icon) likewise come from the color emoji face.
    if has_emoji(&value) {
        let face = emoji_font(&value).unwrap_or_else(font);
        return widget::text(value).font(face).shaping(widget::text::Shaping::Advanced);
    }
    let face = if cfg!(target_os = "macos") && has_key_symbols(&value) {
        Font::with_name("Menlo")
    } else {
        font()
    };
    widget::text(value).font(face)
}

const EMOJI_FAMILY: &str = if cfg!(target_os = "macos") {
    "Apple Color Emoji"
} else if cfg!(target_os = "windows") {
    "Segoe UI Emoji"
} else {
    "Noto Color Emoji"
};

fn system_emoji_face() -> Option<&'static iced::advanced::graphics::text::cosmic_text::Font> {
    use iced::advanced::graphics::text::{cosmic_text, font_system};
    use cosmic_text::fontdb::{Family, Query, Weight};

    static FACE: OnceLock<Option<Arc<cosmic_text::Font>>> = OnceLock::new();
    FACE.get_or_init(|| {
        let mut fonts = font_system().write().ok()?;
        let fonts = fonts.raw();
        let id = fonts.db().query(&Query {
            families: &[Family::Name(EMOJI_FAMILY)],
            ..Query::default()
        })?;
        fonts.get_font(id, Weight::NORMAL)
    })
    .as_deref()
}

pub(super) fn emoji_font(value: &str) -> Option<Font> {
    use iced::advanced::graphics::text::cosmic_text::harfrust;

    if value.is_empty() {
        return None;
    }
    let face = system_emoji_face()?;
    let glyphs = face.as_swash().charmap();
    let supported = value.graphemes(true).all(|cluster| {
        let base = cluster.chars().next().expect("graphemes are nonempty");
        if base.len_utf8() == cluster.len() {
            return glyphs.map(base) != 0;
        }
        // Shape the whole cluster in this face, without font fallback or invisible
        // glyphs for the joiners. A split flag produces two visible glyphs.
        let mut buffer = harfrust::UnicodeBuffer::new();
        buffer.push_str(cluster);
        buffer.guess_segment_properties();
        buffer.set_flags(harfrust::BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        let shaped = face.shaper().shape(buffer, &[]);
        let [glyph] = shaped.glyph_infos() else {
            return false;
        };
        // An unsupported tag sequence may degrade to a plain black flag.
        let has_tags = cluster.chars().any(|c| matches!(c, '\u{e0020}'..='\u{e007f}'));
        glyph.glyph_id != 0 && (!has_tags || glyph.glyph_id != u32::from(glyphs.map(base)))
    });
    supported.then_some(Font::with_name(EMOJI_FAMILY))
}

#[test]
fn a_swatch_is_painted_by_its_fill_or_the_custom_gradient_and_rung_when_selected() {
    let fill = Color::from_rgb8(0x12, 0x34, 0x56);
    let ring = Color::from_rgb8(0xff, 0x00, 0x00);
    let hairline = Color::from_rgb8(0x00, 0xff, 0x00);
    // A preset swatch is a flat fill, not a gradient.
    let plain = swatch_style(fill, false, ring, hairline, false);
    match plain.background {
        Some(iced::Background::Color(color)) => assert_eq!(color, fill, "the swatch wears its own colour"),
        ref other => panic!("a preset swatch is a flat fill, got {other:?}"),
    }
    // The unset custom slot wears the multi-hue gradient instead of any single colour.
    let custom = swatch_style(fill, false, ring, hairline, true);
    assert!(matches!(custom.background, Some(iced::Background::Gradient(_))), "the custom slot is a gradient");
    assert_ne!(custom.background, plain.background, "the gradient is not the picked colour");
    // The border is always drawn: the ring when selected, else the hairline that keeps a pale swatch visible.
    assert_eq!(plain.border.color, hairline, "an unselected swatch wears the hairline");
    assert_eq!(plain.border.width, 2.0);
    assert_eq!(plain.border.radius, iced::border::Radius::from(12.0));
    let selected = swatch_style(fill, true, ring, hairline, false);
    assert_eq!(selected.border.color, ring, "the selected swatch wears its ring");
    assert_ne!(selected.border.color, hairline);
    // A selected custom swatch keeps the ring and the gradient.
    let selected_custom = swatch_style(fill, true, ring, hairline, true);
    assert_eq!(selected_custom.border.color, ring);
    assert!(matches!(selected_custom.background, Some(iced::Background::Gradient(_))));
}

#[test]
fn system_mode_follows_the_os_theme() {
    let preferences = Preferences::default();
    assert_eq!(preferences.mode, Mode::System);
    assert!(!preferences.dark(false));
    assert!(preferences.dark(true));

    let light = Preferences { mode: Mode::Light, ..preferences.clone() };
    assert!(!light.dark(false));
    assert!(!light.dark(true));

    let dark = Preferences { mode: Mode::Dark, ..preferences };
    assert!(dark.dark(false));
    assert!(dark.dark(true));
}

#[cfg(test)]
fn isolated(run: impl FnOnce()) {
    if super::interaction_tests::in_isolated_profile() {
        run();
    }
}

#[test]
fn kde_color_scheme_reports_dark_and_light() {
    assert_eq!(
        parse_kde_dark("[General]\nColorScheme=BreezeDark\n[Colors:Window]\nBackgroundNormal=35,38,41\n"),
        Some(true)
    );
    assert_eq!(
        parse_kde_dark("[Colors:Window]\nBackgroundNormal = 239, 240, 241\n"),
        Some(false)
    );
    assert_eq!(parse_kde_dark("[General]\nColorScheme=MyDarkScheme\n"), Some(true));
    assert_eq!(parse_kde_dark("[General]\nColorScheme=MyLightScheme\n"), Some(false));
    assert_eq!(parse_kde_dark("[General]\nColorScheme=Breeze\n"), Some(false));
    assert_eq!(parse_kde_dark("[General]\nColorScheme=Coffee\n"), None);
    assert_eq!(parse_kde_dark("[Colors:Window]\nBackgroundNormal=#f0f1f2\n"), Some(false));
    assert_eq!(parse_kde_dark("[General]\nBackgroundNormal=0,0,0\n"), None, "the background key in another section is not a scheme");
    assert_eq!(parse_kde_dark("[Colors:Window]\nColorScheme=BreezeDark\n"), None, "a scheme key in the window section is not a background");
    assert_eq!(
        parse_kde_dark("# [Colors:Window]\n# BackgroundNormal=0,0,0\n[General]\nColorScheme=Breeze\n"),
        Some(false),
        "comments and blank lines do not change the scheme"
    );
    assert_eq!(parse_kde_dark("not a config"), None);
}

#[test]
fn kde_color_rejects_malformed_hex_instead_of_panicking() {
    for value in ["#é12345", "#12é456", "#ab😀cd", "#", "#12345", "#1234567", "#gggggg", "#12 456"] {
        assert_eq!(parse_kde_color_dark(value), None, "{value}");
    }
    assert_eq!(parse_kde_color_dark("#ABCDEF"), Some(false), "uppercase hex still parses");
}

#[test]
fn kde_background_luminance_weighs_its_channels() {
    for (value, dark) in [
        ("#ff0000", true),
        ("#ff6700", false),
        ("#648200", true),
        ("#649600", false),
        ("#6496ff", false),
        ("#5587ff", false),
        ("#4b7dff", true),
        ("#0da371", false),
        ("13, 163, 113", false),
    ] {
        assert_eq!(parse_kde_color_dark(value), Some(dark), "{value}");
    }
}

#[test]
fn kde_session_recognizes_either_desktop_marker() {
    isolated(|| {
        unsafe {
            std::env::remove_var("KDE_FULL_SESSION");
            std::env::set_var("XDG_CURRENT_DESKTOP", "ubuntu:GNOME");
        }
        assert!(!kde_session());

        unsafe { std::env::set_var("XDG_CURRENT_DESKTOP", "ubuntu:KDE") };
        assert!(kde_session(), "the desktop name is matched regardless of case");

        unsafe {
            std::env::set_var("XDG_CURRENT_DESKTOP", "GNOME");
            std::env::set_var("KDE_FULL_SESSION", "true");
        }
        assert!(kde_session(), "KDE_FULL_SESSION alone marks a KDE session");
    });
}

#[test]
fn kde_dark_mode_reads_the_active_scheme_from_kdeglobals() {
    isolated(|| {
        let config = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", config.path());
            std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");
            std::env::remove_var("KDE_FULL_SESSION");
        }
        assert_eq!(kde_dark_mode(), None, "a missing kdeglobals has no scheme");

        std::fs::write(config.path().join("kdeglobals"), "[General]\nColorScheme=BreezeDark\n").unwrap();
        assert_eq!(kde_dark_mode(), Some(true));
        std::fs::write(config.path().join("kdeglobals"), "[Colors:Window]\nBackgroundNormal=239,240,241\n").unwrap();
        assert_eq!(kde_dark_mode(), Some(false));

        unsafe { std::env::set_var("XDG_CURRENT_DESKTOP", "GNOME") };
        assert_eq!(kde_dark_mode(), None, "only a KDE session reads the file");

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        std::fs::write(home.path().join(".config/kdeglobals"), "[General]\nColorScheme=BreezeDark\n").unwrap();
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::remove_var("XDG_CURRENT_DESKTOP");
            std::env::set_var("KDE_FULL_SESSION", "true");
            std::env::set_var("HOME", home.path());
        }
        assert_eq!(kde_dark_mode(), Some(true), "HOME/.config is the fallback location");
    });
}

#[test]
fn kde_config_home_ignores_an_empty_or_relative_value() {
    isolated(|| {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        std::fs::write(home.path().join(".config/kdeglobals"), "[General]\nColorScheme=BreezeDark\n").unwrap();
        unsafe {
            std::env::set_var("KDE_FULL_SESSION", "true");
            std::env::remove_var("XDG_CURRENT_DESKTOP");
            std::env::set_var("HOME", home.path());
        }

        for value in ["", "relative/config", "./also-relative"] {
            unsafe { std::env::set_var("XDG_CONFIG_HOME", value) };
            assert_eq!(kde_dark_mode(), Some(true), "XDG_CONFIG_HOME={value:?} falls back to HOME/.config");
        }

        let config = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join("kdeglobals"), "[General]\nColorScheme=Breeze\n").unwrap();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", config.path()) };
        assert_eq!(kde_dark_mode(), Some(false), "an absolute XDG_CONFIG_HOME is used as-is");
    });
}

#[test]
fn system_dark_prefers_the_kde_scheme_over_the_portal() {
    isolated(|| {
        unsafe {
            std::env::remove_var("KDE_FULL_SESSION");
            std::env::remove_var("XDG_CURRENT_DESKTOP");
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert!(!system_dark(false));
        assert!(system_dark(true));

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        std::fs::write(home.path().join(".config/kdeglobals"), "[Colors:Window]\nBackgroundNormal=0,0,0\n").unwrap();
        unsafe {
            std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");
            std::env::set_var("HOME", home.path());
        }
        assert!(system_dark(false), "the KDE scheme wins over the portal");

        std::fs::remove_file(home.path().join(".config/kdeglobals")).unwrap();
        assert!(!system_dark(false), "without the file the retained portal mode returns");
        assert!(system_dark(true), "including the last dark portal choice");
    });
}

#[test]
fn emoji_font_requires_a_single_glyph_per_cluster() {
    if system_emoji_face().is_none() {
        return;
    }

    assert!(emoji_font("🤖").is_some());
    assert!(emoji_font("😀😀").is_some());
    assert!(emoji_font("😀\u{200d}😀").is_none());
}

pub(super) fn has_key_symbols(value: &str) -> bool {
    value.chars().any(|c| matches!(c, '⌘' | '⇧' | '⌥' | '⌃' | '⌄' | '↵' | '⌫' | '⎋' | '⇥' | '↪' | '▦' | '◇' | '↑' | '↓' | '←' | '→'))
}

fn has_emoji(value: &str) -> bool {
    value.chars().any(|c| matches!(u32::from(c), 0x1F000..=0x1FAFF))
}
fn family(value: &str, fallback: Font) -> Font {
    let name = value
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches(['\'', '"']);
    if name.is_empty() {
        return fallback;
    }
    match name.to_ascii_lowercase().as_str() {
        "sans-serif" | "system-ui" | "mona sans" => return UI_FONT,
        "serif" => {
            return Font {
                family: iced::font::Family::Serif,
                ..Font::DEFAULT
            };
        }
        "monospace" => return Font::MONOSPACE,
        _ => {}
    }
    static NAMES: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let Ok(mut names) = NAMES.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return fallback;
    };
    if let Some(name) = names.get(name) {
        return Font::with_name(*name);
    }
    if names.len() >= 512 {
        return fallback;
    }
    let permanent: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(name.to_owned(), permanent);
    Font::with_name(permanent)
}
fn limit_family(value: &mut String) {
    let mut end = value.len().min(256);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

pub(super) fn palette(dark: bool) -> ui::Palette {
    let skin = palette_for(
        Skin::ALL[ACTIVE_THEME
            .load(Ordering::Relaxed)
            .min(Skin::ALL.len() - 1)],
        dark,
    );
    if dark { portal_dark(skin) } else { portal_light(skin) }
}
/// `ink` at `alpha` over `ground`, mixed in sRGB as CSS's color-mix does, and opaque.
pub(super) fn srgb_mix(ground: Color, ink: Color, alpha: f32) -> Color {
    Color::from_rgb(ground.r + (ink.r - ground.r) * alpha, ground.g + (ink.g - ground.g) * alpha, ground.b + (ink.b - ground.b) * alpha)
}
/// Light portal roles (color.css :not(.dark)): white stage and sidebar over the ground canvas,
/// brand blue ink, the 80/72/64 text ladder.
fn portal_light(skin: ui::Palette) -> ui::Palette {
    let ground = super::shell_art::ground(false);
    let ink = |a: f32| srgb_mix(ground.ink_ground, skin.foreground, a);
    ui::Palette {
        background: ground.base, sidebar: ground.sidebar, card: ground.card, accent: super::shell_art::accent().ink(false),
        foreground: skin.foreground, muted: ink(0.72), secondary: ink(0.05), border: ink(0.10),
    }
}
/// Dark mode is the redesign's portal shell: the ground's navy roles over the artwork,
/// with the skin supplying only its foreground (--ui-base).
fn portal_dark(skin: ui::Palette) -> ui::Palette {
    let ground = super::shell_art::ground(true);
    // Opaque: iced blends translucent fills in linear light, where a 5% white reads near 25%.
    let ink = |a: f32| srgb_mix(ground.ink_ground, skin.foreground, a);
    ui::Palette {
        background: ground.base, sidebar: ground.sidebar, card: ground.card, accent: super::shell_art::accent().ink(true),
        foreground: skin.foreground, muted: ink(0.6), secondary: ink(0.05), border: ink(0.08),
    }
}
pub(super) fn palette_for(skin: Skin, dark: bool) -> ui::Palette {
    static TABLE: OnceLock<serde_json::Value> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/theme-presets.json"))
            .expect("stock theme table")
    });
    let entry = &table[skin.id()];
    if !dark && entry.get("darkColors").is_none() {
        return synth_light_palette(&entry["colors"]);
    }
    let values = if dark && entry.get("darkColors").is_some() {
        &entry["darkColors"]
    } else {
        &entry["colors"]
    };
    let get =
        |name: &str, fallback: Color| values[name].as_str().and_then(color).unwrap_or(fallback);
    let background = get("background", if dark { Color::BLACK } else { Color::WHITE });
    let foreground = get("foreground", if dark { Color::WHITE } else { Color::BLACK });
    ui::Palette {
        background,
        foreground,
        sidebar: get("sidebarBackground", get("card", background)),
        secondary: get("secondary", background),
        muted: get("mutedForeground", foreground),
        accent: get("midground", get("primary", foreground)),
        border: get("sidebarBorder", get("border", foreground)),
        card: get("card", background),
    }
}

/// Stock `themes/context.tsx::synthLightColors` at 0284ce17, projected onto
/// the native palette's roles. Previews and the shell share this light variant.
fn synth_light_palette(seed: &serde_json::Value) -> ui::Palette {
    let get = |name: &str, fallback: Color| {
        seed[name].as_str().and_then(color).unwrap_or(fallback)
    };
    let accent = get("ring", get("primary", Color::BLACK));
    // The stock mix helper rounds each sRGB channel to a byte.
    let mix = |base: [u8; 3], amount| {
        let mixed = srgb_mix(
            Color::from_rgb8(base[0], base[1], base[2]),
            accent,
            amount,
        );
        Color::from_rgb8(
            (mixed.r * 255.0).round() as u8,
            (mixed.g * 255.0).round() as u8,
            (mixed.b * 255.0).round() as u8,
        )
    };
    ui::Palette {
        background: Color::WHITE,
        foreground: Color::from_rgb8(22, 22, 22),
        sidebar: mix([250, 250, 250], 0.05),
        secondary: mix([255, 255, 255], 0.10),
        muted: mix([107, 107, 112], 0.16),
        accent: get("midground", accent),
        border: mix([236, 236, 239], 0.14),
        card: Color::WHITE,
    }
}

fn color(value: &str) -> Option<Color> {
    let value = value.trim();
    if value == "transparent" {
        return Some(Color::TRANSPARENT);
    }
    if let Some(hex) = value.strip_prefix('#') {
        let n = u32::from_str_radix(hex, 16).ok()?;
        return match hex.len() {
            6 => Some(Color::from_rgb8((n >> 16) as u8, (n >> 8) as u8, n as u8)),
            3 => Some(Color::from_rgb8(
                ((n >> 8) & 15) as u8 * 17,
                ((n >> 4) & 15) as u8 * 17,
                (n & 15) as u8 * 17,
            )),
            _ => None,
        };
    }
    let inner = value
        .strip_prefix("color-mix(in srgb,")?
        .strip_suffix(')')?;
    let mut depth = 0usize;
    let split = inner.char_indices().find_map(|(i, c)| {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return Some(i),
            _ => {}
        }
        None
    })?;
    let part = |part: &str| -> Option<(Color, Option<f32>)> {
        let part = part.trim();
        if let Some((c, p)) = part.rsplit_once(' ')
            && let Some(p) = p.strip_suffix('%')
        {
            Some((color(c)?, Some(p.parse::<f32>().ok()? / 100.0)))
        } else {
            Some((color(part)?, None))
        }
    };
    let (a, wa) = part(&inner[..split])?;
    let (b, wb) = part(&inner[split + 1..])?;
    let wa = wa.unwrap_or_else(|| 1.0 - wb.unwrap_or(0.5));
    let wb = wb.unwrap_or(1.0 - wa);
    let sum = wa + wb;
    if sum <= 0.0 {
        return None;
    }
    let (wa, wb) = (wa / sum, wb / sum);
    let alpha = a.a * wa + b.a * wb;
    if alpha <= 0.0 {
        return Some(Color::TRANSPARENT);
    }
    Some(Color {
        r: (a.r * a.a * wa + b.r * b.a * wb) / alpha,
        g: (a.g * a.a * wa + b.g * b.a * wb) / alpha,
        b: (a.b * a.a * wa + b.b * b.a * wb) / alpha,
        a: alpha,
    })
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let prefs = &app.appearance.preferences;
    let modes = row![
        mode_button(Mode::Light, prefs.mode),
        mode_button(Mode::Dark, prefs.mode),
        mode_button(Mode::System, prefs.mode)
    ]
    .spacing(2);
    let query = app.appearance.query.trim().to_lowercase();
    let themes: Vec<_> = Skin::ALL
        .into_iter()
        .filter(|skin| query.is_empty() || skin.label().to_lowercase().contains(&query))
        .collect();
    let gallery = responsive(move |size| {
        let per_row = if size.width > 900.0 { 3 } else { 2 };
        let mut grid = column![].spacing(12);
        for group in themes.chunks(per_row) {
            let mut items = row![].spacing(12);
            for skin in group {
                items = items.push(theme_card(*skin, prefs.skin, app.dark));
            }
            if group.len() < per_row {
                items = items.push(Space::new().width(Fill));
            }
            grid = grid.push(items);
        }
        grid.into()
    });
    let make_it_yours = make_it_yours(app);
    // Settings only: onboarding shows the same panel above without this row.
    let layout = row![column![text(tr("Layout")).size(13),text(tr("Classic is the earlier Mercury desktop layout, without artwork. Choosing an artwork returns to the current one.")).size(11).color(p.muted)].spacing(3).width(Fill),
        row![layout_button(tr("Current"), false, app.artwork.is_none()), layout_button(tr("Classic"), true, app.artwork.is_none())].spacing(2)].spacing(16).align_y(Alignment::Center);
    let mut content=column![
        row![text(tr("Interface language")).size(13), Space::new().width(Fill), language_picker(app)]
            .spacing(12).align_y(Alignment::Center),
        make_it_yours,
        layout,
        rule::horizontal(1),
        text(tr("Appearance")).size(14).font(Font{weight:iced::font::Weight::Semibold,..font()}),
        text(tr("Desktop-only. Mode is brightness; theme is palette and chat chrome.")).size(12).color(p.muted),
        row![column![text(tr("Theme")).size(13),text(tr("Desktop palettes only. The selected mode is applied on top.")).size(11).color(p.muted)].spacing(3),Space::new().width(Fill),modes].spacing(16).align_y(Alignment::Center),
        text_input(tr("Search your themes…"),&app.appearance.query).on_input(|value|Message::Appearance(Action::Search(value))).padding(8).size(12),gallery,
        rule::horizontal(1),scale_row(tr("UI Scale"),&crate::tr_format!("Scales text and controls across the whole app. Current: {}%.", "缩放整个应用的文字和控件。目前为 {}%。", "縮放整個應用程式的文字和控制項。目前為 {}%。",prefs.ui_scale),&UI_SCALES,prefs.ui_scale,false,app.dark),
        scale_row(tr("Chat Text Size"),tr("Scales conversation text and the message editor relative to UI Scale. Sidebars and controls stay the same size."),&TEXT_SCALES,prefs.chat_scale,true,app.dark),
        rule::horizontal(1),font_row(app,false),font_row(app,true),rule::horizontal(1),
        row![column![text(tr("Chat Backdrop")).size(13),text(tr("The faint statue image behind the conversation.")).size(11).color(p.muted)].spacing(3),Space::new().width(Fill),widget::toggler(app.backdrop).on_toggle(|_|Message::ToggleBackdrop).size(18)].spacing(16).align_y(Alignment::Center),
        Space::new().height(8),row![column![text(tr("Reopen Last Chat on Launch")).size(13),text(tr("When enabled, the app reopens your most recent chat on cold start. Turn off to always start with a fresh new chat.")).size(11).color(p.muted)].spacing(3),Space::new().width(Fill),widget::toggler(prefs.reopen_last_chat).on_toggle(|value|Message::Appearance(Action::ReopenLastChat(value))).size(18)].spacing(16).align_y(Alignment::Center),
    ].spacing(18);
    if !query.is_empty()
        && Skin::ALL
            .into_iter()
            .all(|skin| !skin.label().to_lowercase().contains(&query))
    {
        content = content.push(
            text(crate::tr_format!("No installed themes match \"{}\".", "已安装的主题中没有匹配「{}」的项。", "已安裝的主題中沒有符合「{}」的項目。",
                app.appearance.query.trim()
            ))
            .size(12)
            .color(p.muted),
        );
    }
    scrollable(
        container(content)
            .padding(iced::Padding {
                top: 4.0,
                right: 32.0,
                bottom: 80.0,
                left: 32.0,
            })
            .width(Fill),
    )
    .height(Fill)
    .into()
}
/// One side of the layout switch; `classic_now` says which layout is showing.
fn layout_button(label: &'static str, classic: bool, classic_now: bool) -> Element<'static, Message> {
    button(text(label).size(12))
        .on_press(Message::PortalLayout { classic })
        .padding([6, 10])
        .style(layout_style(layout_showing(classic, classic_now)))
        .into()
}

/// Whether the button for `classic` stands for the layout showing.
fn layout_showing(classic: bool, classic_now: bool) -> bool { classic == classic_now }

/// A text button, tinted with the accent while its layout is the one showing.
fn layout_style(selected: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |theme, status| {
        let mut s = button::text(theme, status);
        if selected {
            s.background = Some(Color { a: 0.1, ..theme.palette().primary }.into());
        }
        s
    }
}

fn mode_button(mode: Mode, selected: Mode) -> Element<'static, Message> {
    button(text(mode.to_string()).size(12))
        .on_press(Message::Appearance(Action::Mode(mode)))
        .padding([6, 10])
        .style(move |theme, status| {
            let mut s = button::text(theme, status);
            if mode == selected {
                s.background = Some(
                    Color {
                        a: 0.1,
                        ..theme.palette().primary
                    }
                    .into(),
                );
                s.text_color = theme.palette().text;
            }
            s.border.radius = 4.0.into();
            s
        })
        .into()
}
fn theme_card(skin: Skin, selected: Skin, dark: bool) -> Element<'static, Message> {
    let p = palette_for(skin, dark);
    button(
        column![
            container(row![
                container(Space::new().height(45))
                    .width(28)
                    .style(move |_| container::Style {
                        background: Some(p.sidebar.into()),
                        ..Default::default()
                    }),
                container(
                    column![
                        container(Space::new().height(4)).width(52).style(move |_| {
                            container::Style {
                                background: Some(p.accent.into()),
                                ..Default::default()
                            }
                        }),
                        container(Space::new().height(3)).width(80).style(move |_| {
                            container::Style {
                                background: Some(
                                    p.ink(0.2)
                                    .into(),
                                ),
                                ..Default::default()
                            }
                        })
                    ]
                    .spacing(6)
                )
                .padding(9)
                .width(Fill)
            ])
            .width(Fill)
            .style(move |_| container::Style {
                background: Some(p.background.into()),
                ..Default::default()
            }),
            text(skin.label()).size(12)
        ]
        .spacing(8),
    )
    .on_press(Message::Appearance(Action::Skin(skin)))
    .padding(10)
    .width(Fill)
    .style(move |_, _| button::Style {
        background: Some(p.background.into()),
        text_color: p.foreground,
        border: Border {
            color: if skin == selected { p.accent } else { p.border },
            width: if skin == selected { 2.0 } else { 1.0 },
            radius: 7.0.into(),
        },
        ..Default::default()
    })
    .into()
}
fn scale_row<'a>(
    title: &'a str,
    description: &str,
    values: &[u16],
    selected: u16,
    chat: bool,
    dark: bool,
) -> Element<'a, Message> {
    let mut options = row![].spacing(2);
    for value in values {
        let v = *value;
        options = options.push(
            button(text(format!("{v}%")).size(11))
                .on_press(Message::Appearance(if chat {
                    Action::ChatScale(v)
                } else {
                    Action::UiScale(v)
                }))
                .padding([6, 7])
                .style(move |theme, status| {
                    let mut s = button::text(theme, status);
                    if v == selected {
                        s.background = Some(
                            Color {
                                a: 0.1,
                                ..theme.palette().primary
                            }
                            .into(),
                        );
                    }
                    s
                }),
        );
    }
    row![
        column![
            text(title).size(13),
            text(description.to_owned())
                .size(11)
                .color(ui::palette(dark).muted)
        ]
        .spacing(3),
        Space::new().width(Fill),
        options
    ]
    .spacing(16)
    .align_y(Alignment::Center)
    .into()
}
fn font_row(app: &Mercury, terminal: bool) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let prefs = &app.appearance.preferences;
    let (value, options, title, description, placeholder, reset) = if terminal {
        (
            &prefs.terminal_font_family,
            &app.appearance.terminal_options,
            tr("Terminal Font"),
            tr("Choose an installed font for Desktop terminals. Nerd Fonts render Powerlevel10k and shell icons; leave blank to use bundled JetBrains Mono."),
            tr("MesloLGS NF or a CSS font stack"),
            tr("Use default"),
        )
    } else {
        (
            &prefs.font_family,
            &app.appearance.font_options,
            tr("Chat Font"),
            tr("Choose an installed font for chat and the rest of the app. Handy for readability faces such as OpenDyslexic; leave blank to use the theme's font."),
            tr("OpenDyslexic or a CSS font stack"),
            tr("Use theme font"),
        )
    };
    let selected = (!value.is_empty()).then_some(value);
    let choose = move |value| {
        Message::Appearance(if terminal {
            Action::TerminalFont(value)
        } else {
            Action::FontFamily(value)
        })
    };
    let mut reset_button = button(text(reset).size(12))
        .padding([6, 8])
        .style(button::text);
    if !value.is_empty() {
        reset_button = reset_button.on_press(Message::Appearance(if terminal {
            Action::ResetTerminalFont
        } else {
            Action::ResetFont
        }));
    }
    column![
        text(title).size(13),
        text(description).size(11).color(p.muted),
        row![
            widget::combo_box(options, placeholder, selected, choose)
                .on_input(choose)
                .size(13)
                .padding(8)
                .width(Fill),
            reset_button
        ]
        .spacing(12)
        .align_y(Alignment::Center),
        row![
            text(tr("Preview")).size(11).color(p.muted),
            text(tr("The quick brown fox jumps over the lazy dog. 0123456789"))
                .size(14)
                .font(if terminal { terminal_font() } else { font() })
        ]
        .spacing(8)
    ]
    .spacing(9)
    .into()
}

/// The swatch style: the gradient for the unset custom slot, else the given fill, plus its ring.
fn swatch_style(fill: Color, selected: bool, ring: Color, hairline: Color, custom: bool) -> button::Style {
    let border = iced::Border { color: if selected { ring } else { hairline }, width: 2.0, radius: 12.0.into() };
    button::Style {
        background: if custom {
            Some(iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(iced::Radians(std::f32::consts::FRAC_PI_4))
                .add_stop(0.0, Color::from_rgb8(0xb0, 0x12, 0x4f)).add_stop(0.33, Color::from_rgb8(0xf2, 0xf2, 0x00))
                .add_stop(0.66, Color::from_rgb8(0x00, 0xf2, 0x79)).add_stop(1.0, Color::from_rgb8(0x00, 0x00, 0xf2)))))
        } else { Some(fill.into()) },
        border, ..Default::default()
    }
}

/// A 22px colour swatch button. `fill` paints it; a `custom` one wears a multi-hue gradient.
/// `hairline` draws an always-present outline so a pale swatch stays visible on a pale card.
fn swatch(style: button::Style, on_press: Message) -> Element<'static, Message> {
    button(Space::new().width(22).height(22)).padding(0)
        .on_press(on_press)
        .style(move |_, _| style)
        .into()
}

fn preset_swatch_style<T: PartialEq>(fill: Color, choice: T, current: T, palette: ui::Palette) -> button::Style {
    swatch_style(fill, choice == current, palette.foreground, palette.ink(0.18), false)
}

/// "Make it yours" (discovery/make-it-yours.tsx): accent, background, light or dark, artwork.
/// Shared by Settings › Appearance and the first-run splash.
pub(super) fn make_it_yours(app: &Mercury) -> Element<'_, Message> {
    use super::color_picker::{Action as Picker, Which};
    let p = ui::palette(app.dark);
    let prefs = &app.appearance.preferences;
    // "Make it yours" (discovery/make-it-yours.tsx): accent, background, light or dark, artwork.
    let accent = super::shell_art::accent();
    // A hairline keeps a pale swatch (light-mode grounds) visible on the pale settings card.
    let hairline = p.ink(0.18);
    let mut swatches = row![].spacing(10);
    for choice in super::shell_art::ACCENTS {
        swatches = swatches.push(widget::tooltip(swatch(preset_swatch_style(choice.fill(), choice, accent, p), Message::PortalAccent(choice)),
            text(choice.label()).size(11), widget::tooltip::Position::Top));
    }
    // The custom slot opens the picker and wears the current custom colour (or the rainbow when unset).
    swatches = swatches.push(widget::tooltip(swatch(swatch_style(accent.fill(), accent.is_custom(), p.foreground, hairline, accent.shows_rainbow()), Message::ColorPicker(Picker::Open(Which::Accent))),
        text(tr("Custom…")).size(11), widget::tooltip::Position::Top));

    let current = super::shell_art::chosen_ground();
    let mut grounds = row![].spacing(10);
    for choice in super::shell_art::GROUNDS {
        let fill = choice.colors(app.dark).base;
        grounds = grounds.push(widget::tooltip(swatch(preset_swatch_style(fill, choice, current, p), Message::PortalBackground(choice)),
            text(choice.label()).size(11), widget::tooltip::Position::Top));
    }
    grounds = grounds.push(widget::tooltip(swatch(swatch_style(current.colors(app.dark).base, current.is_custom(), p.foreground, hairline, current.shows_rainbow()), Message::ColorPicker(Picker::Open(Which::Background))),
        text(tr("Custom…")).size(11), widget::tooltip::Position::Top));

    let painted = app.artwork.map(|a| super::shell_art::for_mode(a, app.dark));
    let mut tiles = column![].spacing(10);
    for group in super::shell_art::artworks_for(app.dark).chunks(5) {
        let mut line = row![].spacing(10);
        for artwork in group {
            let selected = painted == Some(*artwork); let accent_ink = p.accent;
            let mut tile = column![super::shell_art::thumbnail::<Message>(*artwork, app.dark),
                row![text(artwork.id()[..1].to_uppercase() + &artwork.id()[1..]).size(12), Space::new().width(Fill),
                    text(if selected { tr("Selected") } else { "" }).size(11).color(accent_ink)].padding([6, 8])].spacing(0);
            tile = tile.width(Fill);
            line = line.push(button(tile).padding(0).width(Fill).on_press(Message::PortalArtwork(*artwork)).style(move |_, status| button::Style {
                background: Some(p.ink(0.03).into()),
                border: iced::Border { color: if selected { accent_ink } else if status == button::Status::Hovered { p.ink(0.2) } else { p.ink(0.06) }, width: if selected { 2.0 } else { 1.0 }, radius: 4.0.into() },
                ..Default::default() }));
        }
        for _ in group.len()..5 { line = line.push(Space::new().width(Fill)); }
        tiles = tiles.push(line);
    }
    let mut content = column![
        super::settings::section_title(tr("Make it yours"), app.dark),
        super::settings::card(vec![
            super::settings::card_row(tr("Color"), tr("The accent for buttons, switches, links and selection."), swatches.into(), app.dark),
            super::settings::card_row(tr("Background"), tr("The base colour behind the shell and artwork."), grounds.into(), app.dark),
            super::settings::card_row(tr("Light or dark"), "", row![mode_button(Mode::Light, prefs.mode), mode_button(Mode::Dark, prefs.mode), mode_button(Mode::System, prefs.mode)].spacing(2).into(), app.dark),
        ], app.dark),
    ].spacing(10);
    // The open custom picker sits directly under the card, for whichever slot opened it.
    for which in [super::color_picker::Which::Accent, super::color_picker::Which::Background] {
        if app.color_picker.is_open(which) { content = content.push(super::color_picker::view(app, which)); }
    }
    content = content.push(Space::new().height(6));
    content = content.push(super::settings::section_title(tr("Make it beautiful"), app.dark));
    content = content.push(tiles);
    content.into()
}

#[cfg(test)]
mod tests;
