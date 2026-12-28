//! Port of the redesign's portal shell artwork (app/redesign/artwork.ts and
//! portal-artwork.css) and its dark colour roles (tokens/color.css, raw.css).
//! One artwork is picked per launch, in ARTWORKS order after the previous
//! launch's; its geometry is Figma's, in frame units, scaled to cover the window.
use iced::{Color, Element, Length, widget::{Space, container, image, pin, responsive, stack, svg}};
use std::{
    path::Path,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Artwork { Ascend, Cathedral, Forest, Angel, Sword, Throne, Wing, Karborn, Vanilla, None }

pub(super) const ARTWORKS: [Artwork; 10] = [Artwork::Ascend, Artwork::Cathedral, Artwork::Forest, Artwork::Angel, Artwork::Sword,
    Artwork::Throne, Artwork::Wing, Artwork::Karborn, Artwork::Vanilla, Artwork::None];
/// Launch rotation covers only visual artworks, skipping `Artwork::None`.
const LAUNCH_ARTWORKS: [Artwork; 9] = [Artwork::Ascend, Artwork::Cathedral, Artwork::Forest, Artwork::Angel, Artwork::Sword,
    Artwork::Throne, Artwork::Wing, Artwork::Karborn, Artwork::Vanilla];

const fn rgb(r: u8, g: u8, b: u8) -> Color { Color::from_rgb8(r, g, b) }
/// The artworks' grounds (--portal-artwork-ground-*), flattened.
const GROUND_VANILLA: Color = rgb(13, 13, 27);
const GROUND_WING: Color = rgb(13, 13, 36);
const GROUND_PHOTO: Color = rgb(13, 13, 22);
const GROUND_KARBORN: Color = rgb(0, 0, 29);
const GROUND_LIGHT: Color = rgb(242, 242, 242);

struct Placement { x: f32, y: f32, w: f32, h: f32, shift: f32, over: f32, ground: Color }

impl Artwork {
    pub fn id(self) -> &'static str {
        match self { Self::Ascend => "ascend", Self::Cathedral => "cathedral", Self::Forest => "forest", Self::Angel => "angel", Self::Sword => "sword",
            Self::Throne => "throne", Self::Wing => "wing", Self::Karborn => "karborn", Self::Vanilla => "vanilla", Self::None => "none" }
    }
    pub fn label(self) -> &'static str {
        match self { Self::Ascend => "Ascend", Self::Cathedral => "Cathedral", Self::Forest => "Forest", Self::Angel => "Angel", Self::Sword => "Sword",
            Self::Throne => "Throne", Self::Wing => "Wing", Self::Karborn => "Karborn", Self::Vanilla => "Vanilla", Self::None => "No artwork" }
    }
    fn placement(self) -> Placement {
        let square = |y: f32| Placement { x: -5.0, y, w: 1280.0, h: 1280.0, shift: 0.0, over: 0.0, ground: GROUND_PHOTO };
        match self {
            Self::Vanilla => Placement { x: 78.25, y: -121.76, w: 1113.51, h: 1113.51, shift: 0.0, over: 0.902, ground: GROUND_VANILLA },
            Self::Wing => Placement { x: -169.09, y: -307.08, w: 1548.18, h: 1548.18, shift: 0.0, over: 0.0, ground: GROUND_WING },
            Self::Angel => Placement { x: -226.77, y: -60.53, w: 1557.1, h: 990.63, shift: 166.43, over: 0.30, ground: GROUND_PHOTO },
            Self::Ascend => Placement { x: 10.21, y: -60.02, w: 1296.33, h: 990.11, shift: 151.73, over: 0.0, ground: GROUND_PHOTO },
            Self::Karborn => Placement { x: 45.02, y: -6.0, w: 1179.95, h: 882.0, shift: 0.0, over: 0.0, ground: GROUND_KARBORN },
            Self::Throne => square(-165.0),
            Self::Cathedral | Self::Forest | Self::Sword => square(-205.0),
            Self::None => Placement { x: 0.0, y: 0.0, w: 0.0, h: 0.0, shift: 0.0, over: 0.0, ground: roles::NAVY_STAGE },
        }
    }
    pub fn ground(self) -> Color { self.placement().ground }
    /// One handle per artwork for the life of the app: a handle made in `view` gets a new id every
    /// redraw, and iced then decodes the full-size JPEG again each frame (constant idle CPU).
    fn image(self) -> Option<image::Handle> {
        static HANDLES: [OnceLock<image::Handle>; ARTWORKS.len()] = [const { OnceLock::new() }; ARTWORKS.len()];
        let bytes: &'static [u8] = match self {
            Self::Ascend => include_bytes!("../assets/artwork/ascend.jpg"), Self::Cathedral => include_bytes!("../assets/artwork/cathedral.jpg"),
            Self::Forest => include_bytes!("../assets/artwork/forest.jpg"), Self::Angel => include_bytes!("../assets/artwork/angel.jpg"),
            Self::Sword => include_bytes!("../assets/artwork/sword.jpg"), Self::Throne => include_bytes!("../assets/artwork/throne.jpg"),
            Self::Karborn => include_bytes!("../assets/artwork/karborn.jpg"),
            Self::Wing | Self::Vanilla | Self::None => return None,
        };
        Some(HANDLES[self as usize].get_or_init(|| image::Handle::from_bytes(bytes)).clone())
    }
    fn vector(self) -> Option<svg::Handle> {
        static WING: OnceLock<svg::Handle> = OnceLock::new();
        static GHOST: OnceLock<svg::Handle> = OnceLock::new();
        match self {
            Self::Wing => Some(WING.get_or_init(|| svg::Handle::from_memory(include_bytes!("../assets/artwork/wing.svg").as_slice())).clone()),
            Self::Vanilla => Some(GHOST.get_or_init(|| svg::Handle::from_memory(include_bytes!("../assets/artwork/wing-ghost.svg").as_slice())).clone()),
            _ => None,
        }
    }
}

/// artworkForMode: light mode draws only Vanilla, Ascend, and No artwork.
pub(super) fn for_mode(artwork: Artwork, dark: bool) -> Artwork {
    if dark || matches!(artwork, Artwork::Vanilla | Artwork::Ascend | Artwork::None) { artwork } else { Artwork::Vanilla }
}

/// artworkForLaunch: the artwork after the previous launch's, remembered in the library.
/// Skips `Artwork::None` so default launches always rotate through visual artworks.
pub(super) fn for_launch(root: &Path) -> Artwork {
    let path = root.join("artwork.json");
    let previous = std::fs::read_to_string(&path).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["artwork"].as_str().map(str::to_owned))
        .and_then(|id| LAUNCH_ARTWORKS.iter().position(|a| a.id() == id));
    let next = LAUNCH_ARTWORKS[previous.map_or(0, |i| (i + 1) % LAUNCH_ARTWORKS.len())];
    let _ = std::fs::write(&path, serde_json::json!({ "artwork": next.id() }).to_string());
    next
}

/// The ground and veil the layer paints for an artwork in a mode. Light always paints the canvas;
/// dark keeps each artwork's own ground for the stock look and repaints it only once the user
/// picks a background. `Artwork::None` always paints the flat canvas with no veil.
fn layer_fill(artwork: Artwork, dark: bool) -> (Color, f32) {
    if artwork == Artwork::None {
        return (ground(dark).canvas, 0.0);
    }
    let mut place = artwork.placement();
    if !dark {
        place.ground = ground(false).canvas;
        place.over = if artwork == Artwork::Vanilla { 0.951 } else { 0.85 };
    } else if chosen_ground() != Ground::Navy {
        place.ground = ground(true).canvas;
    }
    (place.ground, place.over)
}

/// The window-filling art layer: the ground, the picture where Figma places
/// it (scaled to cover, shifted beside a docked sidebar), and its tint.
pub(super) fn layer<'a, M: 'a>(artwork: Artwork, dark: bool) -> Element<'a, M> {
    responsive(move |size| {
        let place = artwork.placement();
        let (ground_paint, over) = layer_fill(artwork, dark);
        let unit = (size.width / 1280.0).max(size.height / 880.0);
        let docked = if size.width >= 1024.0 { 1.0 } else { 0.0 };
        let x = size.width / 2.0 + (place.x + place.shift * docked - 635.0) * unit;
        let y = size.height / 2.0 + (place.y - 435.0) * unit;
        let (w, h) = (Length::Fixed(place.w * unit), Length::Fixed(place.h * unit));
        let picture: Element<'a, M> = match (artwork.image(), artwork.vector()) {
            (Some(handle), _) => image(handle).width(w).height(h).content_fit(iced::ContentFit::Fill).into(),
            (None, Some(handle)) => svg(handle).width(w).height(h).into(),
            _ => Space::new().into(),
        };
        stack![
            container(Space::new().width(Length::Fill).height(Length::Fill)).style(move |_| container::Style { background: Some(ground_paint.into()), ..Default::default() }),
            pin(picture).x(x).y(y),
            container(Space::new().width(Length::Fill).height(Length::Fill)).style(move |_| container::Style { background: (over > 0.0).then(|| Color { a: over, ..ground_paint }.into()), ..Default::default() }),
        ].width(Length::Fill).height(Length::Fill).into()
    }).into()
}

/// The stock navy colour roles, pinned so the default ground is byte-identical to the redesign.
pub(super) mod roles {
    use iced::Color;
    /// --portal-surface-stage, solid.
    pub const NAVY_STAGE: Color = super::rgb(13, 13, 35);
    /// --portal-sidebar-background over the photo ground.
    pub const NAVY_SIDEBAR: Color = super::rgb(6, 6, 31);
    /// --portal-composer-fill.
    pub const NAVY_COMPOSER: Color = super::rgb(22, 22, 48);
    /// The stock ink ladder's mixing grounds: navy `(9,9,33)` in dark, paper `(247,247,250)` in light.
    pub const NAVY_INK_GROUND: Color = super::rgb(9, 9, 33);
    pub const PAPER_INK_GROUND: Color = super::rgb(247, 247, 250);
    /// The stock rail fills sit on the navy canvas.
    pub const NAVY_RAIL_BASE: Color = super::rgb(9, 9, 33);
    /// The conversation veil over the stage at the default ground: navy at .943.
    pub fn stage_veil(dark: bool) -> Color { super::ground(dark).veil() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launches_rotate_through_the_artworks() {
        let dir = tempfile::tempdir().unwrap();
        let first = for_launch(dir.path());
        let second = for_launch(dir.path());
        assert_eq!(first, Artwork::Ascend);
        assert_eq!(second, Artwork::Cathedral);
        for _ in 0..7 { assert_ne!(for_launch(dir.path()), Artwork::None); }
        assert_eq!(for_launch(dir.path()), Artwork::Ascend, "wraps after Vanilla, skipping None");
    }
}

// ---------------------------------------------------------------- accents ("Make it yours")
/// store/portal-accent.ts PORTAL_ACCENTS, with raw.css's fill, ink-on-fill and brand inks.
/// `Custom` carries any user-picked colour; it is applied literally.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Accent { Blue, Violet, Pink, Red, Orange, Yellow, Green, Cyan, Custom(Color) }
pub(super) const ACCENTS: [Accent; 8] = [Accent::Blue, Accent::Violet, Accent::Pink, Accent::Red, Accent::Orange, Accent::Yellow, Accent::Green, Accent::Cyan];
const NAVY: Color = rgb(11, 11, 36);

/// Perceived brightness (Rec. 709 luma) of an opaque colour: the app's dark/light test.
pub(super) fn luminance(color: Color) -> f32 { 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b }

impl Accent {
    pub fn id(self) -> &'static str { match self { Self::Blue => "blue", Self::Violet => "violet", Self::Pink => "pink", Self::Red => "red", Self::Orange => "orange", Self::Yellow => "yellow", Self::Green => "green", Self::Cyan => "cyan", Self::Custom(_) => "custom" } }
    pub fn label(self) -> &'static str { match self { Self::Blue => "Blue", Self::Violet => "Violet", Self::Pink => "Pink", Self::Red => "Red", Self::Orange => "Orange", Self::Yellow => "Yellow", Self::Green => "Green", Self::Cyan => "Cyan", Self::Custom(_) => "Custom" } }
    /// Whether this accent carries a typeable colour (the custom slot).
    pub fn is_custom(self) -> bool { matches!(self, Self::Custom(_)) }
    /// The custom slot's swatch wears the rainbow gradient only until a colour is picked.
    pub fn shows_rainbow(self) -> bool { !self.is_custom() }
    /// --portal-raw-accent: brand fills (buttons, switches, selection). A custom colour is the fill.
    pub fn fill(self) -> Color { match self { Self::Blue => rgb(0, 0, 242), Self::Violet => rgb(0x6d, 0x28, 0xd9), Self::Pink => rgb(0xb0, 0x12, 0x4f), Self::Red => rgb(0xc4, 0x0d, 0x0d),
        Self::Orange => rgb(0xa3, 0x3f, 0x00), Self::Yellow => rgb(0xf2, 0xf2, 0x00), Self::Green => rgb(0x00, 0xf2, 0x79), Self::Cyan => rgb(0x00, 0xf2, 0xf2), Self::Custom(c) => c } }
    /// --portal-raw-accent-on: the ink on a brand fill.
    pub fn on(self) -> Color {
        match self {
            Self::Yellow | Self::Green | Self::Cyan => NAVY,
            Self::Custom(c) => contrast_ink(c),
            _ => Color::WHITE,
        }
    }
    /// --portal-raw-accent-ink-{dark,light}: rings, underlines and brand text.
    pub fn ink(self, dark: bool) -> Color {
        if dark { match self { Self::Blue => rgb(0x85, 0x85, 0xff), Self::Violet => rgb(0xb7, 0x9c, 0xff), Self::Pink => rgb(0xff, 0x80, 0xb0), Self::Red => rgb(0xff, 0x80, 0x80),
            Self::Orange => rgb(0xff, 0x9a, 0x52), Self::Yellow => rgb(0xf2, 0xf2, 0x00), Self::Green => rgb(0x3f, 0xd6, 0x8a), Self::Cyan => rgb(0x00, 0xf2, 0xf2),
            Self::Custom(c) => legible(c, ground(dark).sidebar) } }
        else { match self { Self::Red => rgb(0xb0, 0x0c, 0x0c), Self::Yellow => rgb(0x66, 0x60, 0x00), Self::Green => rgb(0x08, 0x6b, 0x36), Self::Cyan => rgb(0x00, 0x69, 0x6b),
            Self::Custom(c) => legible(c, ground(dark).sidebar), other => other.fill() } }
    }
}

/// WCAG contrast ratio between two opaque colours, with the lighter one always on top.
fn contrast(a: Color, b: Color) -> f32 {
    let relative = |c: Color| {
        let linear = |channel: f32| if channel <= 0.04045 { channel / 12.92 } else { ((channel + 0.055) / 1.055).powf(2.4) };
        luminance(Color::from_rgb(linear(c.r), linear(c.g), linear(c.b))) + 0.05
    };
    let (la, lb) = (relative(a), relative(b));
    la.max(lb) / la.min(lb)
}

fn contrast_ink(background: Color) -> Color {
    [Color::WHITE, Color::BLACK]
        .into_iter()
        .max_by(|a, b| contrast(*a, background).total_cmp(&contrast(*b, background)))
        .expect("two contrasting colors")
}

/// Keep readable brand ink. Otherwise move it toward the endpoint with more contrast.
fn legible(color: Color, ground: Color) -> Color {
    with_contrast(color, ground, 3.0)
}

/// Small labels need more contrast than the existing accent decorations.
pub(super) fn small_text(color: Color, ground: Color) -> Color {
    with_contrast(color, ground, 4.5)
}

fn with_contrast(color: Color, ground: Color, minimum: f32) -> Color {
    if contrast(color, ground) >= minimum {
        return color;
    }
    let target = contrast_ink(ground);
    for step in 1..=10 {
        let out = mix(color, target, step as f32 / 10.0);
        if contrast(out, ground) >= minimum {
            return out;
        }
    }
    target
}

static ACTIVE_ACCENT: Mutex<Accent> = Mutex::new(Accent::Blue);
/// A colour shown live across the shell while its accent picker is open (`$accentPreview`), before
/// Apply saves it and Close discards it. It never changes the saved preference.
static ACCENT_PREVIEW: Mutex<Option<Color>> = Mutex::new(None);
pub(super) fn accent() -> Accent {
    if let Some(color) = *ACCENT_PREVIEW.lock().expect("accent preview lock") { return Accent::Custom(color); }
    *ACTIVE_ACCENT.lock().expect("accent lock")
}
pub(super) fn set_accent(accent: Accent) {
    // Saving any accent ends a preview: a preset clears the custom ink, a custom pick is the save.
    *ACCENT_PREVIEW.lock().expect("accent preview lock") = None;
    *ACTIVE_ACCENT.lock().expect("accent lock") = accent;
}
/// Show `color` as the accent without saving it, or `None` to fall back to the saved accent.
pub(super) fn set_accent_preview(color: Option<Color>) { *ACCENT_PREVIEW.lock().expect("accent preview lock") = color; }

// ---------------------------------------------------------------- ground (the base background)
/// The shell's base background colour. Each preset has a light and a dark variant, so the
/// Light/Dark/System mode still chooses the brightness and the preset only sets the family.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Ground { Navy, Charcoal, Slate, Graphite, Plum, Teal, Forest, Espresso, Custom(Color) }
pub(super) const GROUNDS: [Ground; 8] = [Ground::Navy, Ground::Charcoal, Ground::Slate, Ground::Graphite, Ground::Plum, Ground::Teal, Ground::Forest, Ground::Espresso];

/// The surfaces a ground resolves to: the window canvas, the sidebar/right pane, the card
/// (composer) fill, the canvas the artwork sits on, the ground the ink ladder mixes over, and the
/// canvas the rail buttons sit on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GroundColors { pub base: Color, pub sidebar: Color, pub card: Color, pub canvas: Color, pub ink_ground: Color, pub rail_base: Color }
impl GroundColors {
    /// The conversation veil painted over the stage: the base at .943 in dark, white .80 in light.
    pub fn veil(self) -> Color { if luminance(self.base) < 0.4 { Color { a: 0.943, ..self.base } } else { Color { a: 0.80, ..Color::WHITE } } }
}

/// `ink` at `alpha` over `ground`, mixed in sRGB, opaque (iced blends translucent fills in linear light).
pub(super) fn mix(ground: Color, ink: Color, alpha: f32) -> Color {
    Color::from_rgb(ground.r + (ink.r - ground.r) * alpha, ground.g + (ink.g - ground.g) * alpha, ground.b + (ink.b - ground.b) * alpha)
}

impl Ground {
    pub fn id(self) -> &'static str { match self { Self::Navy => "navy", Self::Charcoal => "charcoal", Self::Slate => "slate", Self::Graphite => "graphite", Self::Plum => "plum", Self::Teal => "teal", Self::Forest => "forest", Self::Espresso => "espresso", Self::Custom(_) => "custom" } }
    pub fn label(self) -> &'static str { match self { Self::Navy => "Navy", Self::Charcoal => "Charcoal", Self::Slate => "Slate", Self::Graphite => "Graphite", Self::Plum => "Plum", Self::Teal => "Teal", Self::Forest => "Forest", Self::Espresso => "Espresso", Self::Custom(_) => "Custom" } }
    pub fn is_custom(self) -> bool { matches!(self, Self::Custom(_)) }
    /// The custom slot's swatch wears the rainbow gradient only until a colour is picked.
    pub fn shows_rainbow(self) -> bool { !self.is_custom() }
    /// The light/dark base of a preset. Each light variant is a visible step down from the Navy
    /// paper canvas and keeps its own tint, or the swatch row reads as one flat white in light
    /// mode; brightness stays high enough for the dark ink ladder to survive.
    fn base(self, dark: bool) -> Color {
        match (self, dark) {
            // Stock navy: base = stage, sidebar = the sidebar role, card = the composer role.
            (Self::Navy, true) => roles::NAVY_STAGE,
            (Self::Navy, false) => rgb(0xFA, 0xFA, 0xFA),
            (Self::Charcoal, true) => rgb(0x14, 0x14, 0x16),
            (Self::Charcoal, false) => rgb(0xE2, 0xE2, 0xE6),
            (Self::Slate, true) => rgb(0x18, 0x1C, 0x24),
            (Self::Slate, false) => rgb(0xBF, 0xCF, 0xEE),
            (Self::Graphite, true) => rgb(0x1B, 0x1A, 0x18),
            (Self::Graphite, false) => rgb(0xDC, 0xD3, 0xC4),
            (Self::Plum, true) => rgb(0x1E, 0x12, 0x30),
            (Self::Plum, false) => rgb(0xE5, 0xC8, 0xF0),
            (Self::Teal, true) => rgb(0x0D, 0x22, 0x26),
            (Self::Teal, false) => rgb(0xB9, 0xE5, 0xE0),
            (Self::Forest, true) => rgb(0x12, 0x1F, 0x17),
            (Self::Forest, false) => rgb(0xBF, 0xDD, 0xB6),
            (Self::Espresso, true) => rgb(0x24, 0x18, 0x13),
            (Self::Espresso, false) => rgb(0xEC, 0xD0, 0xA9),
            (Self::Custom(c), _) => c,
        }
    }
    pub fn colors(self, dark: bool) -> GroundColors {
        let base = self.base(dark);
        if dark {
            // Navy pins the redesign's exact sidebar/composer/ink/rail roles; the rest derive.
            if self == Self::Navy {
                return GroundColors { base, sidebar: roles::NAVY_SIDEBAR, card: roles::NAVY_COMPOSER, canvas: base,
                    ink_ground: roles::NAVY_INK_GROUND, rail_base: roles::NAVY_RAIL_BASE };
            }
            GroundColors { base, sidebar: mix(base, Color::BLACK, 0.30), card: mix(base, Color::WHITE, 0.14), canvas: base,
                ink_ground: base, rail_base: base }
        } else if self == Self::Navy {
            GroundColors { base, sidebar: rgb(0xFE, 0xFE, 0xFE), card: Color::WHITE, canvas: GROUND_LIGHT,
                ink_ground: roles::PAPER_INK_GROUND, rail_base: base }
        } else {
            GroundColors { base, sidebar: mix(base, Color::WHITE, 0.55), card: Color::WHITE, canvas: GROUND_LIGHT,
                ink_ground: base, rail_base: base }
        }
    }
}

static ACTIVE_GROUND: Mutex<Ground> = Mutex::new(Ground::Navy);
/// The active ground preset (for marking the selected swatch).
pub(super) fn chosen_ground() -> Ground { *ACTIVE_GROUND.lock().expect("ground lock") }
/// The resolved ground for the mode.
pub(super) fn ground(dark: bool) -> GroundColors { ACTIVE_GROUND.lock().expect("ground lock").colors(dark) }
pub(super) fn set_ground(value: Ground) { *ACTIVE_GROUND.lock().expect("ground lock") = value; }

/// The "Make it yours" choices, remembered in the library.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Choices {
    pub accent: String, pub accent_custom: Option<String>, pub background: String, pub background_custom: Option<String>, pub artwork: Option<String>,
    /// The classic layout: the earlier Mercury desktop shell, without artwork.
    pub classic: bool,
}
fn choices_path(root: &Path) -> std::path::PathBuf { root.join("portal-preferences.json") }
/// Parse `#rgb`/`#rrggbb` into an opaque colour.
pub(super) fn parse_hex(value: &str) -> Option<Color> {
    let hex = value.trim().strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some(rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)),
        3 => Some(rgb(((n >> 8) & 15) as u8 * 17, ((n >> 4) & 15) as u8 * 17, (n & 15) as u8 * 17)),
        _ => None,
    }
}
/// `#rrggbb` for persistence and display.
pub(super) fn hex(color: Color) -> String {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", b(color.r), b(color.g), b(color.b))
}
/// Resolve a saved id (+ its custom hex) to an accent, defaulting to Blue.
fn saved_accent(id: &str, custom: Option<&str>) -> Accent {
    if id == "custom" { return Accent::Custom(custom.and_then(parse_hex).unwrap_or(rgb(0, 0, 242))); }
    ACCENTS.iter().copied().find(|a| a.id() == id).unwrap_or(Accent::Blue)
}
/// Resolve a saved id (+ its custom hex) to a ground, defaulting to Navy.
fn saved_ground(id: &str, custom: Option<&str>) -> Ground {
    if id == "custom" { return Ground::Custom(custom.and_then(parse_hex).unwrap_or(roles::NAVY_STAGE)); }
    GROUNDS.iter().copied().find(|g| g.id() == id).unwrap_or(Ground::Navy)
}
pub(super) fn load_choices(root: &Path) -> Choices {
    let choices: Choices = std::fs::read(choices_path(root)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    set_accent(saved_accent(&choices.accent, choices.accent_custom.as_deref()));
    set_ground(saved_ground(&choices.background, choices.background_custom.as_deref()));
    choices
}
pub(super) fn chosen_artwork(choices: &Choices) -> Option<Artwork> {
    // A pinned Lattice choice predates the flat tile. Never opt that user into rotation.
    let id = match choices.artwork.as_deref()? {
        "lattice" => "none",
        id => id,
    };
    ARTWORKS.iter().copied().find(|a| a.id() == id)
}
/// The artwork the shell draws with, or `None` for the classic layout.
pub(super) fn shell_artwork(root: &Path, choices: &Choices) -> Option<Artwork> {
    (!choices.classic).then(|| chosen_artwork(choices).unwrap_or_else(|| for_launch(root)))
}
/// What a choice change sets: any fields left `None` keep their saved value.
#[derive(Default)]
pub(super) struct Choice { pub accent: Option<Accent>, pub background: Option<Ground>, pub artwork: Option<Artwork>, pub classic: Option<bool> }
pub(super) fn choose(root: &Path, choice: Choice) -> Result<(), String> {
    let mut choices = load_choices(root);
    if let Some(a) = choice.accent {
        choices.accent = a.id().into();
        choices.accent_custom = a.is_custom().then(|| hex(a.fill()));
        set_accent(a);
    }
    if let Some(g) = choice.background {
        choices.background = g.id().into();
        choices.background_custom = g.is_custom().then(|| hex(g.colors(false).base));
        set_ground(g);
    }
    if let Some(a) = choice.artwork { choices.artwork = Some(a.id().into()); }
    if let Some(classic) = choice.classic { choices.classic = classic; }
    std::fs::write(choices_path(root), serde_json::to_vec(&choices).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}
/// artworksFor(mode): light offers Vanilla, Ascend, and No artwork.
pub(super) fn artworks_for(dark: bool) -> Vec<Artwork> { ARTWORKS.into_iter().filter(|a| dark || matches!(a, Artwork::Vanilla | Artwork::Ascend | Artwork::None)).collect() }
fn thumbnail_ground(artwork: Artwork, dark: bool) -> Color {
    if artwork == Artwork::None || !dark { ground(dark).canvas } else { artwork.ground() }
}

/// A small tile of the artwork for the chooser.
pub(super) fn thumbnail<'a, M: 'a>(artwork: Artwork, dark: bool) -> Element<'a, M> {
    let ground = thumbnail_ground(artwork, dark);
    let picture: Element<'a, M> = match (artwork.image(), artwork.vector()) {
        (Some(handle), _) => image(handle).width(Length::Fill).height(Length::Fill).content_fit(iced::ContentFit::Cover).into(),
        (None, Some(handle)) => svg(handle).width(Length::Fill).height(Length::Fill).into(),
        _ => Space::new().into(),
    };
    container(picture).width(Length::Fill).height(Length::Fixed(72.0)).clip(true)
        .style(move |_| container::Style { background: Some(ground.into()), ..Default::default() }).into()
}

#[cfg(test)]
mod ground_tests {
    use super::*;
    use iced::Color;

    #[test]
    fn the_default_navy_ground_reproduces_the_redesign_constants() {
        let dark = Ground::Navy.colors(true);
        assert_eq!(dark.base, rgb(13, 13, 35));
        assert_eq!(dark.sidebar, rgb(6, 6, 31));
        assert_eq!(dark.card, rgb(22, 22, 48));
        let light = Ground::Navy.colors(false);
        assert_eq!(light.base, Color::from_rgb8(0xFA, 0xFA, 0xFA));
        assert_eq!(light.sidebar, Color::from_rgb8(0xFE, 0xFE, 0xFE));
        assert_eq!(light.card, Color::WHITE);
        assert_eq!(light.canvas, GROUND_LIGHT);
    }

    #[test]
    fn presets_resolve_distinct_grounds_and_stay_near_neutral() {
        let mut bases = Vec::new();
        for preset in GROUNDS {
            for dark in [true, false] {
                let colors = preset.colors(dark);
                bases.push(colors.base);
                // Dark presets stay dark, light presets stay light, so text ink survives.
                let value = colors.base.r.max(colors.base.g).max(colors.base.b);
                assert_eq!(value < 0.4, dark, "{} in dark={dark}", preset.id());
            }
        }
        // Every preset is visually distinct from the others in its mode.
        let dark: Vec<_> = GROUNDS.iter().map(|g| hex(g.colors(true).base)).collect();
        let mut unique = dark.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), dark.len(), "presets share a dark base");
    }

    #[test]
    fn every_light_preset_is_visibly_distinct_from_the_navy_canvas() {
        // Regression: the light presets were all F5..FA near-white, so the swatch row read as one
        // flat white. A 3% step was still invisible at swatch size, so each preset must now sit a
        // clear step away from the Navy canvas and keep its own distinguishable tint.
        let navy = Ground::Navy.colors(false).base;
        let mut light = Vec::new();
        for preset in GROUNDS {
            if preset == Ground::Navy { continue; }
            let base = preset.colors(false).base;
            let delta = (base.r - navy.r).abs().max((base.g - navy.g).abs()).max((base.b - navy.b).abs());
            assert!(delta >= 0.08, "{} is only {:.3} from Navy in light", preset.id(), delta);
            // Light presets stay light: the darkest channel is still pale enough for dark ink.
            let lum = base.r * 0.2126 + base.g * 0.7152 + base.b * 0.0722;
            assert!(lum >= 0.65, "{} light base is too dark at {:.3}", preset.id(), lum);
            light.push(hex(base));
        }
        light.sort();
        let total = light.len();
        light.dedup();
        assert_eq!(light.len(), total, "light presets share a base");

        // No two swatches may look alike: every pair differs by a visible step on some channel.
        for i in 0..GROUNDS.len() {
            for j in (i + 1)..GROUNDS.len() {
                let (a, b) = (GROUNDS[i].colors(false).base, GROUNDS[j].colors(false).base);
                let delta = (a.r - b.r).abs().max((a.g - b.g).abs()).max((a.b - b.b).abs());
                assert!(delta >= 0.05, "{} and {} read the same in light", GROUNDS[i].id(), GROUNDS[j].id());
            }
        }
    }

    #[test]
    fn the_default_ground_keeps_the_stock_ink_and_rail_grounds() {
        // The ink ladder and rail fills mixed over these grounds in the redesign; a preset keeps them
        // so the default chrome stays byte-identical.
        assert_eq!(Ground::Navy.colors(true).ink_ground, rgb(9, 9, 33));
        assert_eq!(Ground::Navy.colors(true).rail_base, rgb(9, 9, 33));
        assert_eq!(Ground::Navy.colors(false).ink_ground, rgb(247, 247, 250));
        // A non-default ground mixes over its own base instead of the navy.
        assert_eq!(Ground::Plum.colors(true).ink_ground, Ground::Plum.colors(true).base);
    }

    #[test]
    fn a_custom_ground_uses_the_picked_colour_verbatim() {
        let picked = Color::from_rgb8(0x24, 0x18, 0x13);
        let colors = Ground::Custom(picked).colors(true);
        assert_eq!(colors.base, picked);
        // Its sidebar is a shade of the same colour, not the navy default.
        assert_ne!(colors.sidebar, roles::NAVY_SIDEBAR);
    }

    #[test]
    fn a_custom_accent_keeps_its_fill_and_picks_a_readable_label() {
        let light = Color::from_rgb8(0xf2, 0xf2, 0x00);
        let dark = Color::from_rgb8(0x20, 0x10, 0x30);
        assert_eq!(Accent::Custom(light).fill(), light);
        assert_eq!(Accent::Custom(light).on(), Color::BLACK, "dark ink on a bright fill");
        assert_eq!(Accent::Custom(dark).on(), Color::WHITE, "light ink on a dark fill");
        let medium = rgb(0x80, 0x80, 0x80);
        assert!(contrast(Accent::Custom(medium).on(), medium) >= 4.5, "label contrast on mid-gray");
    }

    // The active accent/ground are process-wide, so these two cases share one test to keep
    // parallel test threads from racing on the statics.
    #[test]
    fn choices_round_trip_and_an_old_file_defaults_to_navy_and_blue() {
        let dir = tempfile::tempdir().unwrap();
        let picked_accent = Accent::Custom(Color::from_rgb8(0x12, 0x34, 0x56));
        let background = Ground::Custom(Color::from_rgb8(0x0a, 0x0b, 0x0c));
        choose(dir.path(), Choice { accent: Some(picked_accent), background: Some(background), artwork: None, classic: None }).unwrap();
        let saved = load_choices(dir.path());
        assert_eq!(saved.accent, "custom");
        assert_eq!(saved.background, "custom");
        assert_eq!(saved.accent_custom.as_deref(), Some("#123456"));
        assert_eq!(saved.background_custom.as_deref(), Some("#0a0b0c"));
        assert_eq!(accent(), picked_accent);
        assert_eq!(chosen_ground(), ground_of("#0a0b0c"));

        // The pre-background schema: only accent and artwork.
        let old = tempfile::tempdir().unwrap();
        std::fs::write(old.path().join("portal-preferences.json"), br#"{"accent":"green","artwork":"ascend"}"#).unwrap();
        let saved = load_choices(old.path());
        assert_eq!(saved.accent, "green");
        assert_eq!(saved.background, "");
        assert_eq!(accent(), Accent::Green);
        assert_eq!(chosen_ground(), Ground::Navy, "a missing background falls back to Navy");
        assert!(!saved.classic, "a file from before the layout choice keeps the current layout");
        assert_eq!(shell_artwork(old.path(), &saved), Some(Artwork::Ascend));

        // The classic layout draws no artwork and survives a restart; picking an artwork leaves it.
        choose(old.path(), Choice { classic: Some(true), ..Default::default() }).unwrap();
        let saved = load_choices(old.path());
        assert!(saved.classic);
        assert_eq!(shell_artwork(old.path(), &saved), None);
        assert_eq!(saved.artwork.as_deref(), Some("ascend"), "the artwork is kept for the way back");
        choose(old.path(), Choice { classic: Some(false), ..Default::default() }).unwrap();
        assert_eq!(shell_artwork(old.path(), &load_choices(old.path())), Some(Artwork::Ascend));

        // No artwork keeps the Current layout active and paints only the flat ground canvas.
        choose(old.path(), Choice { artwork: Some(Artwork::None), classic: Some(false), ..Default::default() }).unwrap();
        let saved = load_choices(old.path());
        assert!(!saved.classic);
        assert_eq!(saved.artwork.as_deref(), Some("none"));
        assert_eq!(shell_artwork(old.path(), &saved), Some(Artwork::None));
        assert_eq!(layer_fill(Artwork::None, true), (ground(true).canvas, 0.0));
        assert_eq!(layer_fill(Artwork::None, false), (ground(false).canvas, 0.0));
        assert_eq!(Artwork::None.label(), "No artwork");

        let mut legacy = load_choices(old.path());
        legacy.artwork = Some("lattice".into());
        assert_eq!(shell_artwork(old.path(), &legacy), Some(Artwork::None));
        legacy.classic = true;
        assert_eq!(shell_artwork(old.path(), &legacy), None);

        // A live preview overrides the shell accent until a saved choice replaces it.
        let preview = Color::from_rgb8(0xae, 0x77, 0xff);
        set_accent_preview(Some(preview));
        assert_eq!(accent(), Accent::Custom(preview));
        set_accent(Accent::Blue);
        assert_eq!(accent(), Accent::Blue, "saving an accent ends the preview");

        // Leave the process on the defaults for any other test that reads the statics.
        set_accent(Accent::Blue);
        set_ground(Ground::Navy);
    }

    #[test]
    fn the_veil_is_the_dark_base_at_its_alpha_and_white_in_light() {
        // Dark keeps the ground's colour and only drops its alpha, which is what the browser paints.
        let dark = Ground::Navy.colors(true).veil();
        assert_eq!((dark.r, dark.g, dark.b), (roles::NAVY_STAGE.r, roles::NAVY_STAGE.g, roles::NAVY_STAGE.b));
        assert!((dark.a - 0.943).abs() < 1e-6, "dark veils at .943, not {}", dark.a);
        // Light veils white instead of the pale base, so the stage reads as paper, not a grey wash.
        let light = Ground::Navy.colors(false).veil();
        assert_eq!((light.r, light.g, light.b, light.a), (1.0, 1.0, 1.0, 0.80));
        // A custom bright ground counts as light; a dark one keeps its own colour.
        let bright = Ground::Custom(Color::from_rgb8(0xF0, 0xF0, 0xF0)).colors(true).veil();
        assert_eq!((bright.r, bright.a), (1.0, 0.80));
        let dim = Ground::Custom(Color::from_rgb8(0x10, 0x10, 0x10)).colors(true).veil();
        assert!((dim.a - 0.943).abs() < 1e-6 && dim.r < 0.1);
        assert_eq!(Ground::Custom(rgb(102, 102, 102)).colors(true).veil(), Color { a: 0.80, ..Color::WHITE }, "the threshold uses the light veil");
        // The role helper resolves the active ground for the mode.
        set_ground(Ground::Plum);
        assert_eq!(roles::stage_veil(false), Ground::Plum.colors(false).veil());
        assert_eq!(roles::stage_veil(true), Ground::Plum.colors(true).veil());
        set_ground(Ground::Navy);
    }

    #[test]
    fn mix_blends_in_srgb_and_stays_opaque() {
        let ground = Color::from_rgb8(0, 0, 0);
        assert_eq!(mix(ground, Color::WHITE, 0.0), ground, "no alpha keeps the ground");
        assert_eq!(mix(ground, Color::WHITE, 1.0), Color::WHITE, "full alpha is the ink");
        let half = mix(ground, Color::WHITE, 0.5);
        assert!((half.r - 0.5).abs() < 1e-6 && (half.g - 0.5).abs() < 1e-6 && (half.b - 0.5).abs() < 1e-6);
        assert_eq!(half.a, 1.0, "the mix is opaque, never translucent");
        // Each channel mixes on its own, so a tinted ink only moves the channels it differs on.
        let tinted = mix(Color::from_rgb8(0, 0, 0), Color::from_rgb8(255, 0, 128), 0.5);
        assert!((tinted.r - 0.5).abs() < 1e-6 && tinted.g == 0.0 && (tinted.b - (128.0 / 255.0 / 2.0)).abs() < 1e-6);
    }

    #[test]
    fn luminance_weighs_the_channels_by_perceived_brightness() {
        assert_eq!(luminance(Color::BLACK), 0.0);
        assert!((luminance(Color::WHITE) - 1.0).abs() < 1e-6);
        // Rec. 709: green reads brightest, then red, then blue.
        let (r, g, b) = (luminance(rgb(255, 0, 0)), luminance(rgb(0, 255, 0)), luminance(rgb(0, 0, 255)));
        assert!((r - 0.2126).abs() < 1e-6 && (g - 0.7152).abs() < 1e-6 && (b - 0.0722).abs() < 1e-6, "got {r}, {g}, {b}");
        assert!(g > r && r > b, "green outranks red outranks blue");
    }

    #[test]
    fn contrast_puts_the_lighter_colour_on_top_and_is_symmetric() {
        let white = Color::WHITE;
        let black = Color::BLACK;
        // (1 + .05) / (0 + .05) = 21:1, the WCAG maximum.
        assert!((contrast(white, black) - 21.0).abs() < 1e-5);
        assert!((contrast(black, white) - 21.0).abs() < 1e-5, "the order of the pair does not matter");
        assert!((contrast(white, white) - 1.0).abs() < 1e-6, "a colour against itself is 1:1");
        let grey = Color::from_rgb8(0x80, 0x80, 0x80);
        assert!(contrast(white, grey) < 21.0 && contrast(white, grey) > 1.0);
        // Adjacent 8-bit colors on either side of the sRGB transfer threshold.
        assert!((contrast(rgb(10, 10, 10), black) - 1.0607).abs() < 1e-4);
        assert!((contrast(rgb(11, 11, 11), black) - 1.0669).abs() < 1e-4);
    }

    #[test]
    fn small_notices_and_keycaps_stay_readable_on_every_ground() {
        let error = rgb(0xcf, 0x22, 0x2e);
        let neutral = rgb(0x77, 0x77, 0x77);
        for ground in GROUNDS.into_iter().chain([Ground::Custom(neutral)]) {
            for dark in [false, true] {
                let colors = ground.colors(dark);
                let ink = if dark { Color::WHITE } else { rgb(18, 18, 18) };
                let muted = mix(colors.ink_ground, ink, 0.6);
                let cap = mix(colors.ink_ground, ink, 0.1);
                for (text, fill) in [(error, colors.base), (muted, colors.base), (muted, cap)] {
                    let adjusted = small_text(text, fill);
                    assert!(contrast(adjusted, fill) >= 4.5, "{ground:?}, dark={dark}");
                    if contrast(text, fill) >= 4.5 { assert_eq!(adjusted, text); }
                }
            }
        }
        assert!(contrast(small_text(neutral, neutral), neutral) >= 4.5);
    }

    #[test]
    fn legible_keeps_a_readable_colour_and_lifts_one_that_is_not() {
        // Already clear of the ground: the picked colour is applied exactly.
        let clear = rgb(0xff, 0xff, 0xff);
        assert_eq!(legible(clear, Color::BLACK), clear, "a readable ink is untouched");
        // Too close to the ground: it is nudged toward white in dark mode until it clears 3:1.
        let quiet = rgb(0x30, 0x30, 0x30);
        let lifted = legible(quiet, rgb(0x20, 0x20, 0x20));
        assert!(contrast(lifted, rgb(0x20, 0x20, 0x20)) >= 3.0, "dark mode lifts toward white");
        assert!(lifted.r > quiet.r && (lifted.r - lifted.g).abs() < 1e-6, "and moves all channels together");
        assert!(lifted.r < 1.0, "a small adjustment keeps more of the selected color than white");
        // Light mode moves toward black instead, so a pale ink darkens.
        let pale = rgb(0xfa, 0xfa, 0xfa);
        let deepened = legible(pale, rgb(0xff, 0xff, 0xff));
        assert!(contrast(deepened, rgb(0xff, 0xff, 0xff)) >= 3.0, "light mode darkens toward black");
        assert!(deepened.r < pale.r);
        for (color, dark) in [(Color::WHITE, true), (Color::BLACK, false)] {
            let surface = Ground::Custom(color).colors(dark).sidebar;
            assert!(contrast(legible(color, surface), surface) >= 3.0, "rendered custom surface: {surface:?}");
        }
    }

    #[test]
    fn a_custom_accent_uses_its_legible_ink_on_each_mode() {
        set_ground(Ground::Navy);
        let picked = Ground::Navy.colors(true).sidebar;
        // Against the sidebar the picked colour is invisible, so the dark ink is lifted away from it.
        let dark_ink = Accent::Custom(picked).ink(true);
        assert!(contrast(dark_ink, picked) >= 3.0, "the dark ring clears 3:1 on the sidebar");
        assert_ne!(dark_ink, picked, "the ring is not the fill itself");
        let light_picked = Ground::Navy.colors(false).sidebar;
        let light_ink = Accent::Custom(light_picked).ink(false);
        assert!(contrast(light_ink, light_picked) >= 3.0, "the light ring clears 3:1 on the sidebar");
    }

    #[test]
    fn every_choice_has_its_own_id_label_and_custom_flag() {
        // A label is what the swatch tooltip shows; "" or a placeholder would leave it unnamed.
        let mut accents = Vec::new();
        for accent in ACCENTS {
            assert!(!accent.id().is_empty() && !accent.label().is_empty(), "{:?} is unnamed", accent);
            assert!(!accent.is_custom(), "{accent:?} is a preset, not the custom slot");
            assert_eq!(accent.label().to_ascii_lowercase(), accent.id(), "{accent:?} label and id disagree");
            accents.push(accent.id());
        }
        accents.push(Accent::Custom(Color::WHITE).id());
        let total = accents.len();
        let mut unique = accents.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), total, "two accents share an id: {accents:?}");
        let custom = Accent::Custom(Color::WHITE);
        assert_eq!((custom.id(), custom.label(), custom.is_custom()), ("custom", "Custom", true));

        let mut grounds = Vec::new();
        for ground in GROUNDS {
            assert!(!ground.id().is_empty() && !ground.label().is_empty(), "{ground:?} is unnamed");
            assert!(!ground.is_custom(), "{ground:?} is a preset, not the custom slot");
            assert_eq!(ground.label().to_ascii_lowercase(), ground.id(), "{ground:?} label and id disagree");
            grounds.push(ground.id());
        }
        grounds.push(Ground::Custom(Color::WHITE).id());
        let total = grounds.len();
        let mut unique = grounds;
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), total, "two grounds share an id");
        let custom = Ground::Custom(Color::WHITE);
        assert_eq!((custom.id(), custom.label(), custom.is_custom()), ("custom", "Custom", true));
    }

    #[test]
    fn brand_fills_put_dark_ink_on_the_bright_ones_only() {
        // The three bright brands invert to navy ink; the rest keep white, so no label sinks in.
        for accent in [Accent::Yellow, Accent::Green, Accent::Cyan] {
            assert_eq!(accent.on(), NAVY, "{accent:?} is bright");
        }
        for accent in [Accent::Blue, Accent::Violet, Accent::Pink, Accent::Red, Accent::Orange] {
            assert_eq!(accent.on(), Color::WHITE, "{accent:?} is dark");
        }
        // A preset's ink is its own fill in light and a lifted variant on dark.
        assert_eq!(Accent::Blue.ink(false), Accent::Blue.fill(), "light brand ink is the fill");
        for accent in ACCENTS {
            assert_ne!(accent.ink(true), Color::TRANSPARENT, "{accent:?} needs a dark-mode ink");
        }
        assert_eq!(Accent::Red.ink(false), rgb(0xb0, 0x0c, 0x0c), "light red is darkened for text");
    }

    #[test]
    fn saved_choices_resolve_by_id_and_fall_back_when_unknown() {
        // A known id resolves to that preset, whatever the custom hex says.
        assert_eq!(saved_accent("violet", None), Accent::Violet);
        assert_eq!(saved_ground("plum", None), Ground::Plum);
        // An unknown or empty id falls back rather than panicking.
        assert_eq!(saved_accent("", None), Accent::Blue);
        assert_eq!(saved_accent("not-an-accent", None), Accent::Blue);
        assert_eq!(saved_ground("", None), Ground::Navy);
        assert_eq!(saved_ground("not-a-ground", None), Ground::Navy);
        // The custom id always reads its hex; a missing or bad one falls back to the default fill.
        assert_eq!(saved_accent("custom", Some("#123456")), Accent::Custom(Color::from_rgb8(0x12, 0x34, 0x56)));
        assert_eq!(saved_accent("custom", None), Accent::Custom(rgb(0, 0, 242)));
        assert_eq!(saved_accent("custom", Some("garbage")), Accent::Custom(rgb(0, 0, 242)));
        assert_eq!(saved_ground("custom", Some("#0a0b0c")), Ground::Custom(Color::from_rgb8(0x0a, 0x0b, 0x0c)));
        assert_eq!(saved_ground("custom", None), Ground::Custom(roles::NAVY_STAGE));
        // A custom id never resolves to a preset, even when the hex is unusable.
        assert!(saved_accent("custom", Some("garbage")).is_custom());
        assert!(saved_ground("custom", Some("garbage")).is_custom());
    }

    #[test]
    fn a_saved_artwork_resolves_by_id_and_an_unknown_one_is_none() {
        let artwork = |id: &str| Choices { artwork: Some(id.into()), ..Default::default() };
        assert_eq!(chosen_artwork(&artwork("ascend")), Some(Artwork::Ascend));
        assert_eq!(chosen_artwork(&artwork("vanilla")), Some(Artwork::Vanilla));
        assert_eq!(chosen_artwork(&artwork("not-an-artwork")), None);
        assert_eq!(chosen_artwork(&Choices::default()), None, "no saved artwork is no pick");
        // Every artwork id round-trips, so none is unreachable from the file.
        for one in ARTWORKS {
            assert_eq!(chosen_artwork(&artwork(one.id())), Some(one), "{} does not round-trip", one.id());
        }
    }

    #[test]
    fn parse_hex_keeps_each_digit_in_its_own_channel() {
        // 0x123456: red 0x12, green 0x34, blue 0x56. A bitwise-or or shifted mask mixes them.
        assert_eq!(parse_hex("#123456"), Some(Color::from_rgb8(0x12, 0x34, 0x56)));
        assert_eq!(parse_hex("#0f0f0f"), Some(Color::from_rgb8(0x0f, 0x0f, 0x0f)));
        // Each 3-digit nibble doubles to its channel and nothing else.
        assert_eq!(parse_hex("#f00"), Some(Color::from_rgb8(0xff, 0x00, 0x00)));
        assert_eq!(parse_hex("#0f0"), Some(Color::from_rgb8(0x00, 0xff, 0x00)));
        assert_eq!(parse_hex("#00f"), Some(Color::from_rgb8(0x00, 0x00, 0xff)));
        assert_eq!(parse_hex("#abc"), Some(Color::from_rgb8(0xaa, 0xbb, 0xcc)));
        // Whitespace is trimmed around the whole value only.
        assert_eq!(parse_hex("  #123456  "), Some(Color::from_rgb8(0x12, 0x34, 0x56)));
        assert_eq!(parse_hex("#12345g"), None, "a non-hex digit rejects the whole value");
        assert_eq!(parse_hex("#"), None);
        assert_eq!(parse_hex(""), None);
    }

    #[test]
    fn the_layer_paints_the_ground_the_chosen_preset_asks_for() {
        set_ground(Ground::Navy);
        // Dark keeps each artwork's own stock ground, so the default look is byte-identical.
        for artwork in ARTWORKS {
            let (ground, _) = layer_fill(artwork, true);
            assert_eq!(ground, artwork.placement().ground, "{} repainted its stock ground", artwork.id());
        }
        // Light always paints the canvas and veils the wing ghost less than the photos.
        assert_eq!(layer_fill(Artwork::Ascend, false), (ground(false).canvas, 0.85));
        assert_eq!(layer_fill(Artwork::Vanilla, false), (ground(false).canvas, 0.951), "the ghost is veiled lighter");
        assert_ne!(layer_fill(Artwork::Vanilla, false).1, layer_fill(Artwork::Ascend, false).1);

        // Picking a preset in dark repaints the canvas with that preset's shade.
        set_ground(Ground::Plum);
        let (ground, over) = layer_fill(Artwork::Ascend, true);
        assert_eq!(ground, Ground::Plum.colors(true).canvas, "the picked preset covers the photo");
        assert_ne!(ground, Artwork::Ascend.placement().ground, "and no longer the artwork's own ground");
        assert_eq!(over, Artwork::Ascend.placement().over, "the veil is the artwork's own");
        // A custom ground is painted the same way.
        let picked = Color::from_rgb8(0x0a, 0x0b, 0x0c);
        set_ground(Ground::Custom(picked));
        assert_eq!(layer_fill(Artwork::Wing, true).0, picked);
        assert_eq!(thumbnail_ground(Artwork::None, true), picked);
        assert_eq!(thumbnail_ground(Artwork::None, false), super::ground(false).canvas);
        assert_eq!(thumbnail_ground(Artwork::Ascend, false), super::ground(false).canvas);
        assert_eq!(thumbnail_ground(Artwork::Ascend, true), Artwork::Ascend.ground());
        // Vanilla is still only veiled at its own rate under a preset.
        assert_eq!(layer_fill(Artwork::Vanilla, true).1, Artwork::Vanilla.placement().over);
        set_ground(Ground::Navy);
    }

    #[test]
    fn for_mode_limits_light_to_the_light_artworks_and_none() {
        // Light offers Vanilla, Ascend, and No artwork; anything else falls back to Vanilla.
        assert_eq!(for_mode(Artwork::Ascend, false), Artwork::Ascend);
        assert_eq!(for_mode(Artwork::Vanilla, false), Artwork::Vanilla);
        assert_eq!(for_mode(Artwork::None, false), Artwork::None);
        assert_eq!(for_mode(Artwork::Forest, false), Artwork::Vanilla, "a photo falls back in light");
        assert_eq!(for_mode(Artwork::Wing, false), Artwork::Vanilla, "even the vector wing");
        // Dark keeps whatever was chosen.
        for artwork in ARTWORKS {
            assert_eq!(for_mode(artwork, true), artwork);
        }
        // The chooser's list agrees with the fallback.
        let light = artworks_for(false);
        assert_eq!(light, [Artwork::Ascend, Artwork::Vanilla, Artwork::None], "in the chooser's order");
        for artwork in ARTWORKS {
            assert_eq!(light.contains(&artwork), for_mode(artwork, false) == artwork, "{} is offered but not shown", artwork.id());
        }
        assert_eq!(artworks_for(true), ARTWORKS, "dark offers every artwork including None");
        // The square photos start above the canvas so their crop covers the top edge.
        assert_eq!(Artwork::Throne.placement().y, -165.0);
        for artwork in [Artwork::Cathedral, Artwork::Forest, Artwork::Sword] {
            assert_eq!(artwork.placement().y, -205.0);
        }
        for artwork in ARTWORKS {
            let vector = matches!(artwork, Artwork::Wing | Artwork::Vanilla);
            assert_eq!(artwork.vector().is_some(), vector);
            assert_eq!(artwork.image().is_some(), !vector && artwork != Artwork::None);
        }
    }

    fn ground_of(hexcode: &str) -> Ground { Ground::Custom(parse_hex(hexcode).unwrap()) }

    #[test]
    fn the_custom_swatch_wears_the_rainbow_only_until_a_colour_is_picked() {
        let custom_accent = Accent::Custom(Color::from_rgb8(0x12, 0x34, 0x56));
        assert!(!custom_accent.shows_rainbow(), "a picked accent shows its own colour");
        assert!(Accent::Cyan.shows_rainbow(), "an unset custom slot shows the rainbow");
        let custom_ground = ground_of("#0a0b0c");
        assert!(!custom_ground.shows_rainbow(), "a picked background shows its own colour");
        assert!(Ground::Espresso.shows_rainbow(), "the unset background slot shows the rainbow");
    }

    #[test]
    fn the_hex_helpers_round_trip_and_reject_garbage() {
        assert_eq!(parse_hex("#fff"), Some(Color::from_rgb8(255, 255, 255)));
        assert_eq!(parse_hex("fff"), None, "no leading #");
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(hex(Color::from_rgb8(0x0d, 0x0d, 0x23)), "#0d0d23");
    }
}
