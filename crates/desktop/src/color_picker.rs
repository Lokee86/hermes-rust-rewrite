//! A self-contained HSV colour picker for the "Make it yours" accent and background slots.
//! A saturation/value square, a hue slider and a hex field; an accent pick previews live across
//! the shell (`$accentPreview`) until Apply saves it or Close discards it, and Reset restores the
//! default preset. Colours are applied literally, including combinations that read poorly.
use crate::i18n::tr;
use super::{Mercury, shell_art, ui};
use iced::{
    Alignment, Border, Color, Element, Fill, Length, Point, Rectangle, Theme, mouse,
    widget::{
        Space, button, canvas, column, container, row, slider, text, text_input,
    },
};

/// Which slot the open picker edits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Which { Accent, Background }

/// Hue in degrees [0, 360), saturation and value in [0, 1].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Hsv { pub h: f32, pub s: f32, pub v: f32 }

impl Hsv {
    pub fn to_color(self) -> Color {
        let c = self.v * self.s;
        let h = self.h.rem_euclid(360.0) / 60.0;
        let x = c * (1.0 - (h % 2.0 - 1.0).abs());
        let (r, g, b) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = self.v - c;
        Color { r: r + m, g: g + m, b: b + m, a: 1.0 }
    }
    pub fn from_color(color: Color) -> Self {
        let (r, g, b) = (color.r, color.g, color.b);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d == 0.0 {
            0.0
        } else if max == r {
            60.0 * ((g - b) / d)
        } else if max == g {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        Self { h: h.rem_euclid(360.0), s: if max == 0.0 { 0.0 } else { d / max }, v: max }
    }
}

#[derive(Default)]
pub(super) struct State {
    /// The slot being edited, if the picker is open.
    open: Option<Which>,
    hsv: Hsv,
    hex: String,
    /// Set while the hex field holds an unparseable value, so Apply can refuse it.
    hex_error: bool,
}
impl Default for Hsv { fn default() -> Self { Hsv { h: 220.0, s: 0.85, v: 0.95 } } }

#[derive(Clone, Debug)]
pub(super) enum Action {
    /// Open the picker on a slot, seeded from its current colour.
    Open(Which),
    /// The saturation/value square was dragged: (s, v).
    Sv(f32, f32),
    Hue(f32),
    Hex(String),
    Apply,
    Reset,
    Close,
}

impl State {
    pub(super) fn is_open(&self, which: Which) -> bool { self.open == Some(which) }
    fn seed(&mut self, which: Which, color: Color) {
        self.hsv = Hsv::from_color(color);
        self.hex = shell_art::hex(color);
        self.hex_error = false;
        self.open = Some(which);
    }
}

/// While the accent slot is open, paint the whole shell with the picked colour immediately; the
/// saved preference only changes on Apply. The background slot has no live preview.
fn preview_accent(app: &Mercury) {
    if app.color_picker.is_open(Which::Accent) {
        shell_art::set_accent_preview(Some(app.color_picker.hsv.to_color()));
    }
}

pub(super) fn update(app: &mut Mercury, action: Action) -> iced::Task<super::Message> {
    match action {
        Action::Open(which) => {
            shell_art::set_accent_preview(None);
            let color = match which {
                Which::Accent => shell_art::accent().fill(),
                Which::Background => shell_art::ground(app.dark).base,
            };
            app.color_picker.seed(which, color);
        }
        Action::Sv(s, v) => {
            app.color_picker.hsv.s = s.clamp(0.0, 1.0);
            app.color_picker.hsv.v = v.clamp(0.0, 1.0);
            app.color_picker.hex = shell_art::hex(app.color_picker.hsv.to_color());
            app.color_picker.hex_error = false;
            preview_accent(app);
        }
        Action::Hue(h) => {
            app.color_picker.hsv.h = h.rem_euclid(360.0);
            app.color_picker.hex = shell_art::hex(app.color_picker.hsv.to_color());
            app.color_picker.hex_error = false;
            preview_accent(app);
        }
        Action::Hex(value) => {
            app.color_picker.hex = value.clone();
            match shell_art::parse_hex(&value) {
                Some(color) => {
                    app.color_picker.hsv = Hsv::from_color(color);
                    app.color_picker.hex_error = false;
                    preview_accent(app);
                }
                // An unfinished value keeps the last valid preview, as the hex text keeps its typing.
                None => app.color_picker.hex_error = !value.trim().is_empty(),
            }
        }
        Action::Reset => {
            shell_art::set_accent_preview(None);
            let Some(which) = app.color_picker.open.take() else { return iced::Task::none() };
            let choice = match which {
                Which::Accent => shell_art::Choice { accent: Some(shell_art::Accent::Blue), ..Default::default() },
                Which::Background => shell_art::Choice { background: Some(shell_art::Ground::Navy), ..Default::default() },
            };
            if let Some(library) = &app.library && let Err(e) = shell_art::choose(library.root(), choice) {
                app.error(crate::tr_format!("Could not save the color: {e}", "无法保存颜色：{e}", "無法儲存顏色：{e}"));
            }
        }
        Action::Apply => {
            if app.color_picker.hex_error {
                return iced::Task::none();
            }
            shell_art::set_accent_preview(None);
            let Some(which) = app.color_picker.open.take() else { return iced::Task::none() };
            let color = app.color_picker.hsv.to_color();
            let choice = match which {
                Which::Accent => shell_art::Choice { accent: Some(shell_art::Accent::Custom(color)), ..Default::default() },
                Which::Background => shell_art::Choice { background: Some(shell_art::Ground::Custom(color)), ..Default::default() },
            };
            if let Some(library) = &app.library && let Err(e) = shell_art::choose(library.root(), choice) {
                app.error(crate::tr_format!("Could not save the color: {e}", "无法保存颜色：{e}", "無法儲存顏色：{e}"));
            }
        }
        Action::Close => {
            shell_art::set_accent_preview(None);
            app.color_picker.open = None;
        }
    }
    iced::Task::none()
}

/// The inline picker panel, shown under the "Make it yours" card when a Custom swatch opens it.
pub(super) fn view(app: &Mercury, which: Which) -> Element<'_, super::Message> {
    let p = ui::palette(app.dark);
    let state = &app.color_picker;
    let title = match which { Which::Accent => tr("Custom accent"), Which::Background => tr("Custom background") };
    let preview = state.hsv.to_color();
    let swatch = container(Space::new().width(40).height(40))
        .style(move |_| preview_style(preview, p.ink(0.2)));
    let square: Element<'_, super::Message> = canvas(SvSquare { hsv: state.hsv }).width(Length::Fixed(220.0)).height(Length::Fixed(150.0)).into();
    let act = super::Message::ColorPicker;
    let hue = slider(0.0..=360.0, state.hsv.h, move |h| act(Action::Hue(h))).step(1.0_f32).width(220);
    let hex_field = text_input("#rrggbb", &state.hex).on_input(move |v| act(Action::Hex(v))).padding([6, 8]).size(12);
    let mut warns = column![].spacing(4);
    if state.hex_error { warns = warns.push(text(tr("Not a colour. Use #rgb or #rrggbb.")).size(11).color(Color::from_rgb8(0xc4, 0x0d, 0x0d))); }
    let apply = button(text(tr("Apply")).size(12)).padding([6, 12]).on_press(act(Action::Apply))
        .style(move |theme, status| { let mut s = button::text(theme, status); s.background = Some(shell_art::accent().fill().into()); s.text_color = shell_art::accent().on(); s.border.radius = 4.0.into(); s });
    let reset = button(text(tr("Reset")).size(12)).padding([6, 12]).on_press(act(Action::Reset)).style(ui::quiet_button);
    let close = button(text(tr("Close")).size(12)).padding([6, 12]).on_press(act(Action::Close)).style(ui::quiet_button);
    let body = container(column![
        row![text(title).size(13).font(ui::medium()).color(p.foreground), Space::new().width(Fill), swatch].spacing(12).align_y(Alignment::Center),
        row![square, column![text(tr("Hue")).size(11).color(p.muted), hue, hex_field, warns].spacing(8).width(Fill)].spacing(14),
        row![Space::new().width(Fill), reset, close, apply].spacing(6),
    ].spacing(12)).padding(12).width(Fill);
    // Reuse the settings card role so the panel sits on the ground like the row above it.
    crate::settings::card(vec![body.into()], app.dark)
}

fn preview_style(color: Color, outline: Color) -> container::Style {
    container::Style { background: Some(color.into()), border: Border { color: outline, width: 1.0, radius: 6.0.into() }, ..Default::default() }
}

/// The saturation (x) / value (y) square for the current hue.
struct SvSquare { hsv: Hsv }

/// Whether the pointer is dragging inside the square, so a held move keeps sampling.
#[derive(Default)]
struct Drag { holding: bool }

/// Map a cursor position *relative to the square's top-left* to (saturation, value).
fn sv_at(relative: Point, size: iced::Size) -> (f32, f32) {
    let s = (relative.x / size.width.max(1.0)).clamp(0.0, 1.0);
    let v = 1.0 - (relative.y / size.height.max(1.0)).clamp(0.0, 1.0);
    (s, v)
}

/// The band count across each axis of the square.
const STEPS: u32 = 24;
const LAST_BAND: f32 = (STEPS - 1) as f32;

/// The value a row stands for: it falls from 1 at the top to 0 at the bottom.
fn band_value(row: u32) -> f32 { 1.0 - row as f32 / LAST_BAND }

/// The saturation a column stands for: it sweeps from 0 at the left to 1 at the right.
fn band_saturation(col: u32) -> f32 { col as f32 / LAST_BAND }

/// The top-left corner of a band in a square of `size`: each band starts one step along.
fn band_origin(size: iced::Size, row: u32, col: u32) -> Point {
    Point::new(size.width * col as f32 / STEPS as f32, size.height * row as f32 / STEPS as f32)
}

/// One band's size: a step across plus a pixel, so neighbouring bands meet without a seam.
fn band_size(size: iced::Size) -> iced::Size {
    iced::Size::new(size.width / STEPS as f32 + 1.0, size.height / STEPS as f32 + 1.0)
}

/// Where the ring marking the current saturation/value sits in a square of `size`.
fn marker(hsv: Hsv, size: iced::Size) -> Point {
    Point::new(hsv.s * size.width, (1.0 - hsv.v) * size.height)
}

impl canvas::Program<super::Message> for SvSquare {
    type State = Drag;

    fn update(&self, state: &mut Drag, event: &canvas::Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<super::Message>> {
        // `position_in`/`position_from` both return coordinates *relative* to the canvas origin,
        // so the sample must not subtract `bounds` again.
        let sample = |relative: Point| {
            let (s, v) = sv_at(relative, bounds.size());
            canvas::Action::publish(super::Message::ColorPicker(Action::Sv(s, v))).and_capture()
        };
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                // `position_in` returns the point relative to the canvas, already bounds-checked.
                let position = cursor.position_in(bounds)?;
                state.holding = true;
                Some(sample(position))
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => { state.holding = false; None }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.holding => {
                // Track while held even past the square's edge; `sv_at` clamps to the range.
                let position = cursor.position_from(bounds.position())?;
                Some(sample(position))
            }
            _ => None,
        }
    }

    fn draw(&self, _state: &Drag, renderer: &iced::Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        // Value falls as thin horizontal bands; saturation sweeps left→right across each.
        for row in 0..STEPS {
            let v = band_value(row);
            for col in 0..STEPS {
                let s = band_saturation(col);
                let color = Hsv { h: self.hsv.h, s, v }.to_color();
                frame.fill(&canvas::Path::rectangle(band_origin(bounds.size(), row, col), band_size(bounds.size())), color);
            }
        }
        // A ring marking the current sat/value.
        let marker = marker(self.hsv, bounds.size());
        frame.stroke(&canvas::Path::circle(marker, 6.0), canvas::Stroke::default().with_color(Color::WHITE).with_width(2.0));
        frame.stroke(&canvas::Path::circle(marker, 7.0), canvas::Stroke::default().with_color(Color::BLACK).with_width(1.0));
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _state: &Drag, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if cursor.is_over(bounds) { mouse::Interaction::Crosshair } else { mouse::Interaction::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction_tests::isolated_ui_test;
    use crate::Message;

    fn close(a: Color, b: Color) -> bool { (a.r - b.r).abs() < 0.01 && (a.g - b.g).abs() < 0.01 && (a.b - b.b).abs() < 0.01 }

    #[test]
    fn the_picker_edits_its_slot_and_apply_saves_the_picked_colour() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();

            // Opening the accent slot seeds it from the active accent and marks it open.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            assert!(app.color_picker.is_open(Which::Accent));
            assert_eq!(app.color_picker.hex, shell_art::hex(shell_art::Accent::Blue.fill()), "seeded from the accent");

            // Dragging the square and moving the hue both rewrite the hex field and clear an error.
            app.color_picker.hex_error = true;
            let _ = app.update(Message::ColorPicker(Action::Sv(0.5, 0.5)));
            assert_eq!((app.color_picker.hsv.s, app.color_picker.hsv.v), (0.5, 0.5));
            assert!(!app.color_picker.hex_error, "a drag clears the invalid-hex warning");
            assert_eq!(app.color_picker.hex, shell_art::hex(app.color_picker.hsv.to_color()));
            let _ = app.update(Message::ColorPicker(Action::Hue(120.0)));
            assert_eq!(app.color_picker.hsv.h, 120.0);
            let _ = app.update(Message::ColorPicker(Action::Hue(-60.0)));
            assert_eq!(app.color_picker.hsv.h, 300.0, "the hue wraps into range");

            // A typed colour replaces the hsv; a bad one only records an error.
            let _ = app.update(Message::ColorPicker(Action::Hex("#123456".into())));
            assert_eq!(app.color_picker.hex, "#123456");
            assert!(app.color_picker.is_open(Which::Accent), "typing does not close the picker");
            let _ = app.update(Message::ColorPicker(Action::Hex("#nope".into())));
            assert!(app.color_picker.hex_error, "an unparseable value is refused");
            let _ = app.update(Message::ColorPicker(Action::Hex("".into())));
            assert!(!app.color_picker.hex_error, "an empty field is an unfinished colour, not an error");

            // Apply writes the accent slot and closes the picker.
            let _ = app.update(Message::ColorPicker(Action::Hex("#123456".into())));
            let _ = app.update(Message::ColorPicker(Action::Apply));
            assert!(!app.color_picker.is_open(Which::Accent), "Apply closes the picker");
            let saved = shell_art::load_choices(&root);
            assert_eq!(saved.accent, "custom");
            assert_eq!(saved.accent_custom.as_deref(), Some("#123456"));
            assert_eq!(shell_art::accent(), shell_art::Accent::Custom(Color::from_rgb8(0x12, 0x34, 0x56)));

            // The background slot is independent: opening it seeds from the ground, Apply saves a
            // custom background, and the accent is left where it was.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Background)));
            assert!(app.color_picker.is_open(Which::Background) && !app.color_picker.is_open(Which::Accent));
            assert_eq!(app.color_picker.hex, shell_art::hex(shell_art::ground(app.dark).base));
            let _ = app.update(Message::ColorPicker(Action::Hex("#0a0b0c".into())));
            let _ = app.update(Message::ColorPicker(Action::Apply));
            let saved = shell_art::load_choices(&root);
            assert_eq!(saved.background, "custom");
            assert_eq!(saved.background_custom.as_deref(), Some("#0a0b0c"));
            assert_eq!(saved.accent_custom.as_deref(), Some("#123456"), "the accent survives a background change");
            assert_eq!(shell_art::chosen_ground(), shell_art::Ground::Custom(Color::from_rgb8(0x0a, 0x0b, 0x0c)));
            let _ = app.update(Message::ColorPicker(Action::Apply));
            let _ = app.update(Message::ColorPicker(Action::Reset));
            let saved = shell_art::load_choices(&root);
            assert_eq!(saved.accent_custom.as_deref(), Some("#123456"), "queued actions cannot alter the other slot");
            assert_eq!(saved.background_custom.as_deref(), Some("#0a0b0c"));

            // Reset returns each slot to its preset and closes the picker.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Background)));
            let _ = app.update(Message::ColorPicker(Action::Reset));
            assert!(!app.color_picker.is_open(Which::Background));
            assert_eq!(shell_art::chosen_ground(), shell_art::Ground::Navy, "Background resets to Navy");
            assert_eq!(shell_art::load_choices(&root).background, "navy");
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            let _ = app.update(Message::ColorPicker(Action::Reset));
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue, "Accent resets to Blue");
            assert_eq!(shell_art::load_choices(&root).accent, "blue");
            assert_eq!(shell_art::load_choices(&root).background, "navy", "resetting the accent keeps the background");

            // Close leaves the saving alone.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            let _ = app.update(Message::ColorPicker(Action::Close));
            assert!(!app.color_picker.is_open(Which::Accent) && !app.color_picker.is_open(Which::Background));
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue, "Close saves nothing");
        });
    }

    #[test]
    fn the_accent_preview_repaints_the_shell_live_and_only_apply_saves_it() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let saved = |root: &std::path::Path| -> shell_art::Choices {
                std::fs::read(root.join("portal-preferences.json")).ok()
                    .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
            };
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue, "the default accent is Blue");

            // Typing a valid hex previews it across the whole shell at once, without saving it.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            let _ = app.update(Message::ColorPicker(Action::Hex("#ae77ff".into())));
            assert_eq!(shell_art::hex(shell_art::accent().fill()), "#ae77ff");
            assert_eq!(shell_art::accent().id(), "custom");
            assert_ne!(saved(&root).accent, "custom", "the preview is not persisted");

            // An unfinished value keeps the last valid preview and flags the field.
            let _ = app.update(Message::ColorPicker(Action::Hex("#nope".into())));
            assert!(app.color_picker.hex_error);
            assert_eq!(shell_art::hex(shell_art::accent().fill()), "#ae77ff");

            // Dragging the square and the hue repaints live too, matching the hex field.
            let _ = app.update(Message::ColorPicker(Action::Sv(0.5, 0.5)));
            let dragged = shell_art::hex(shell_art::accent().fill());
            assert_ne!(dragged, "#ae77ff");
            assert_eq!(dragged, app.color_picker.hex);
            let _ = app.update(Message::ColorPicker(Action::Hue(120.0)));
            assert_eq!(shell_art::hex(shell_art::accent().fill()), app.color_picker.hex);

            // Close discards the preview and leaves the saved Blue accent.
            let _ = app.update(Message::ColorPicker(Action::Close));
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue);
            assert_ne!(saved(&root).accent, "custom");

            // Editing the background slot never previews the accent.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Background)));
            let _ = app.update(Message::ColorPicker(Action::Hex("#0a0b0c".into())));
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue);
            let _ = app.update(Message::ColorPicker(Action::Close));

            // Reset drops the preview and returns the slot to Blue without saving the pick.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            let _ = app.update(Message::ColorPicker(Action::Hex("#abcdef".into())));
            assert_eq!(shell_art::hex(shell_art::accent().fill()), "#abcdef");
            let _ = app.update(Message::ColorPicker(Action::Reset));
            assert_eq!(shell_art::accent(), shell_art::Accent::Blue);
            assert_eq!(saved(&root).accent, "blue");

            // Apply commits the previewed colour and ends the preview.
            let _ = app.update(Message::ColorPicker(Action::Open(Which::Accent)));
            let _ = app.update(Message::ColorPicker(Action::Hex("#123456".into())));
            let _ = app.update(Message::ColorPicker(Action::Apply));
            assert_eq!(shell_art::hex(shell_art::accent().fill()), "#123456");
            assert_eq!(shell_art::accent().id(), "custom");
            let persisted = saved(&root);
            assert_eq!(persisted.accent, "custom");
            assert_eq!(persisted.accent_custom.as_deref(), Some("#123456"));
            assert!(!app.color_picker.is_open(Which::Accent));
        });
    }

    #[test]
    fn a_click_maps_the_cursor_to_the_square_not_the_window() {
        // Regression: the sample once subtracted the canvas offset twice, so any click at a real
        // on-screen position clamped to saturation 0 / value 1 and always picked white.
        let size = iced::Size::new(220.0, 150.0);
        // Top-left of the square is saturation 0, value 1 (white).
        assert_eq!(sv_at(Point::new(0.0, 0.0), size), (0.0, 1.0));
        // Bottom-right is full saturation, no value (black).
        assert_eq!(sv_at(Point::new(220.0, 150.0), size), (1.0, 0.0));
        // The middle is half/half, not a clamped corner.
        let (s, v) = sv_at(Point::new(110.0, 75.0), size);
        assert!((s - 0.5).abs() < 1e-6 && (v - 0.5).abs() < 1e-6, "got ({s}, {v})");
        // A click far inside the window still resolves inside the square.
        let (s, v) = sv_at(Point::new(33.0, 120.0), size);
        assert!(s > 0.0 && s < 1.0 && v > 0.0 && v < 1.0, "got ({s}, {v})");
    }

    #[test]
    fn one_slot_is_open_at_a_time_and_seeding_fills_the_editor() {
        let mut state = State::default();
        assert!(!state.is_open(Which::Accent) && !state.is_open(Which::Background), "nothing is open at first");
        state.seed(Which::Accent, Color::from_rgb8(0x12, 0x34, 0x56));
        assert!(state.is_open(Which::Accent), "the seeded slot is the open one");
        assert!(!state.is_open(Which::Background), "and only that slot");
        assert_eq!(state.hex, "#123456", "the field shows the seeded colour");
        state.seed(Which::Background, Color::from_rgb8(0x0a, 0x0b, 0x0c));
        assert!(state.is_open(Which::Background) && !state.is_open(Which::Accent), "seeding moves the open slot");
        assert!(!state.hex_error);
        state.open = None;
        assert!(!state.is_open(Which::Accent) && !state.is_open(Which::Background), "closing leaves no slot open");
    }

    #[test]
    fn each_hue_sector_paints_the_expected_channels() {
        // Full saturation and value put one or two channels at 1 and the rest at 0, so a deleted
        // or swapped arm changes the colour.
        let at = |h: f32| Hsv { h, s: 1.0, v: 1.0 }.to_color();
        for (h, expected) in [
            (0.0, Color::from_rgb8(255, 0, 0)),
            (30.0, Color::from_rgb8(255, 128, 0)),
            (60.0, Color::from_rgb8(255, 255, 0)),
            (120.0, Color::from_rgb8(0, 255, 0)),
            (180.0, Color::from_rgb8(0, 255, 255)),
            (240.0, Color::from_rgb8(0, 0, 255)),
            (300.0, Color::from_rgb8(255, 0, 255)),
            (360.0, Color::from_rgb8(255, 0, 0)),
        ] {
            assert!(close(at(h), expected), "hue {h} painted {:?}", at(h));
        }
        // Between the primary sectors the shared channel falls while the third rises.
        for hue in [30.0, 90.0, 150.0, 210.0, 270.0, 330.0] {
            let color = at(hue);
            let high = [color.r, color.g, color.b].iter().filter(|c| **c > 0.99).count();
            assert_eq!(high, 1, "hue {hue} mixes two sectors: {color:?}");
        }
    }

    #[test]
    fn from_color_reads_the_hue_from_whichever_channel_dominates() {
        // Each primary lands on its own sector, which pins which branch ran and its sign.
        for (color, hue) in [
            (Color::from_rgb8(255, 0, 0), 0.0),
            (Color::from_rgb8(0, 255, 0), 120.0),
            (Color::from_rgb8(0, 0, 255), 240.0),
            // Red is the largest channel and blue exceeds green, so the hue wraps below zero.
            (Color::from_rgb8(255, 0, 255), 300.0),
            // Green is the largest channel here; blue above red moves 128/255 of a sector toward cyan.
            (Color::from_rgb8(0, 255, 128), 120.0 + 60.0 * 128.0 / 255.0),
            (Color::from_rgb8(32, 128, 96), 160.0),
            // Blue is the largest channel; red above green moves 64/255 of a sector toward magenta.
            (Color::from_rgb8(64, 0, 255), 240.0 + 60.0 * 64.0 / 255.0),
            (Color::from_rgb8(96, 32, 128), 280.0),
        ] {
            let hsv = Hsv::from_color(color);
            assert!((hsv.h - hue).abs() < 0.01, "{color:?} read as hue {} not {hue}", hsv.h);
        }
        // A colour spread across all three channels still resolves a hue between its extremes.
        let mid = Hsv::from_color(Color::from_rgb8(128, 128, 0));
        assert!((mid.h - 60.0).abs() < 0.01, "yellow-ish reads as {}", mid.h);
        // Greys have no hue at all.
        for grey in [Color::BLACK, Color::WHITE, Color::from_rgb8(0x80, 0x80, 0x80)] {
            let hsv = Hsv::from_color(grey);
            assert_eq!((hsv.h, hsv.s), (0.0, 0.0), "{grey:?} is not tinted");
            assert!((hsv.v - grey.r).abs() < 1e-6);
        }
    }

    #[test]
    fn the_square_samples_on_press_and_while_held_but_not_after_release() {
        use canvas::Program;
        let bounds = Rectangle::new(Point::new(100.0, 50.0), iced::Size::new(220.0, 150.0));
        let square = SvSquare { hsv: Hsv { h: 120.0, s: 0.2, v: 0.8 } };
        // The cursor at the square's centre, in window coordinates.
        let inside = mouse::Cursor::Available(Point::new(210.0, 125.0));
        let pressed = canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let released = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let moved = canvas::Event::Mouse(mouse::Event::CursorMoved { position: Point::new(210.0, 125.0) });
        let published = |action: canvas::Action<crate::Message>| action.into_inner().0;

        let mut drag = Drag::default();
        let action = square.update(&mut drag, &pressed, bounds, inside).expect("a press inside samples");
        assert!(drag.holding, "a press starts the drag");
        match published(action).expect("the press publishes a sample") {
            crate::Message::ColorPicker(Action::Sv(s, v)) => assert!((s - 0.5).abs() < 1e-6 && (v - 0.5).abs() < 1e-6, "sampled at the centre: ({s}, {v})"),
            other => panic!("expected an sv sample, got {other:?}"),
        }

        // A held move keeps sampling, even outside the square where `sv_at` clamps.
        let action = square.update(&mut drag, &moved, bounds, inside).expect("a held move samples");
        assert!(published(action).is_some());
        let outside = mouse::Cursor::Available(Point::new(400.0, 300.0));
        let action = square.update(&mut drag, &moved, bounds, outside).expect("a held move past the edge still samples");
        match published(action).expect("the clamped move publishes") {
            crate::Message::ColorPicker(Action::Sv(s, v)) => assert_eq!((s, v), (1.0, 0.0), "past the corner clamps to full saturation, no value"),
            other => panic!("expected an sv sample, got {other:?}"),
        }

        // Releasing ends the drag and publishes nothing.
        assert!(square.update(&mut drag, &released, bounds, inside).is_none(), "a release samples nothing");
        assert!(!drag.holding, "a release ends the drag");

        // With no drag in flight a move is ignored, as is any other event.
        assert!(square.update(&mut drag, &moved, bounds, inside).is_none(), "a move with no drag does nothing");
        let wheel = canvas::Event::Mouse(mouse::Event::WheelScrolled { delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 } });
        assert!(square.update(&mut drag, &wheel, bounds, inside).is_none());
        assert!(square.update(&mut drag, &canvas::Event::Mouse(mouse::Event::CursorLeft), bounds, inside).is_none());
    }

    #[test]
    fn the_square_draws_its_bands_and_marks_the_current_point() {
        let size = iced::Size::new(220.0, 150.0);
        // Each row/column stands for its own share of the range, so the corners are the extremes.
        assert_eq!(band_value(0), 1.0, "the top row is full value");
        assert_eq!(band_value(STEPS - 1), 0.0, "the bottom row is no value");
        assert_eq!(band_saturation(0), 0.0, "the left column is un-saturated");
        assert_eq!(band_saturation(STEPS - 1), 1.0, "the right column is full saturation");
        // Mid-way is half, not a clamped or scaled corner.
        let mid = (STEPS - 1) / 2;
        assert!((band_value(mid) - 0.5).abs() < 0.03, "row {mid} is {}", band_value(mid));
        assert!((band_saturation(mid) - 0.5).abs() < 0.03, "column {mid} is {}", band_saturation(mid));

        // Bands step across the square and overlap by one pixel so no seam shows.
        assert_eq!(band_origin(size, 0, 0), Point::new(0.0, 0.0));
        assert_eq!(band_origin(size, 0, STEPS - 1), Point::new(220.0 * (STEPS - 1) as f32 / STEPS as f32, 0.0));
        assert_eq!(band_origin(size, STEPS / 2, STEPS / 2), Point::new(110.0, 75.0), "the midpoint aligns on both axes");
        assert_eq!(band_size(size), iced::Size::new(220.0 / STEPS as f32 + 1.0, 150.0 / STEPS as f32 + 1.0));
        // The last band reaches past the edge, so the square has no unpainted rim.
        let last = band_origin(size, STEPS - 1, STEPS - 1);
        assert!(last.x + band_size(size).width > size.width && last.y + band_size(size).height > size.height);

        // The marker sits at the current saturation/value: left-top is no sat / full value.
        assert_eq!(marker(Hsv { h: 0.0, s: 0.0, v: 1.0 }, size), Point::new(0.0, 0.0));
        assert_eq!(marker(Hsv { h: 0.0, s: 1.0, v: 0.0 }, size), Point::new(220.0, 150.0));
        assert_eq!(marker(Hsv { h: 0.0, s: 0.5, v: 0.5 }, size), Point::new(110.0, 75.0));

        use canvas::Program;
        use iced_core::renderer::Headless;
        let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
            crate::appearance::UI_FONT, 16.into(), Some("tiny-skia"),
        )).unwrap();
        let square = SvSquare { hsv: Hsv { h: 0.0, s: 0.5, v: 0.5 } };
        assert!(!square.draw(&Drag::default(), &renderer, &Theme::Light, Rectangle::with_size(size), mouse::Cursor::Unavailable).is_empty());
    }

    #[test]
    fn the_preview_paints_the_selected_color_and_outlines_it() {
        let color = Color::from_rgb8(0xf0, 0xea, 0xd6);
        let style = preview_style(color, Color::BLACK);
        assert_eq!(style.background, Some(color.into()));
        assert_eq!(style.border.color, Color::BLACK);
        assert_eq!(style.border.width, 1.0);
    }

    #[test]
    fn the_square_shows_a_crosshair_only_under_the_pointer() {
        use canvas::Program;
        let bounds = Rectangle::new(Point::new(10.0, 20.0), iced::Size::new(220.0, 150.0));
        let square = SvSquare { hsv: Hsv::default() };
        let drag = Drag::default();
        let over = mouse::Cursor::Available(Point::new(100.0, 100.0));
        let away = mouse::Cursor::Available(Point::new(500.0, 500.0));
        assert_eq!(square.mouse_interaction(&drag, bounds, over), mouse::Interaction::Crosshair);
        assert_eq!(square.mouse_interaction(&drag, bounds, away), mouse::Interaction::default());
    }

    #[test]
    fn hsv_round_trips_through_rgb() {
        for color in [Color::from_rgb8(0, 0, 242), Color::from_rgb8(0xf2, 0xf2, 0x00), Color::from_rgb8(0x6d, 0x28, 0xd9), Color::from_rgb8(0x1e, 0x12, 0x30)] {
            assert!(close(Hsv::from_color(color).to_color(), color), "round trip failed for {color:?}");
        }
    }

    #[test]
    fn hex_parses_six_and_three_digit_forms() {
        assert_eq!(shell_art::parse_hex("#0000f2"), Some(Color::from_rgb8(0, 0, 242)));
        assert_eq!(shell_art::parse_hex("#fff"), Some(Color::from_rgb8(255, 255, 255)));
        assert_eq!(shell_art::parse_hex("not a colour"), None);
        assert_eq!(shell_art::parse_hex("#12345"), None);
    }

    #[test]
    fn hex_formats_back_to_the_same_value() {
        for color in [Color::from_rgb8(13, 13, 35), Color::from_rgb8(250, 250, 250)] {
            assert_eq!(shell_art::parse_hex(&shell_art::hex(color)), Some(color));
        }
    }
}
