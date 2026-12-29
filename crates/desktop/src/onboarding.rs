//! First-run "Welcome to Mercury" splash (discovery/first-time-splash.tsx):
//! step 1 lists the places in the nav, step 2 is "Make it yours" and the way in.
//! Shown once per library; reopened from the command palette. Someone who already had chats when
//! the library first met this splash gets "Mercury got a new look" (rename-splash.tsx) instead: each
//! classic name beside its new one, what it is for and their own count of it.
mod keys;
#[cfg(feature = "onboarding-guide")]
use mercury_onboarding_plugin::{Action as Reply, Guide};

use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::{self, DISPLAY_FONT, Mode, text};
use crate::color_picker::Which;
use iced::keyboard;
use iced::{Alignment, Color, Element, Fill, Padding, widget::{Space, button, column, container, opaque, row}};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    #[cfg(feature = "onboarding-guide")]
    Guide(Reply),
    #[cfg(feature = "onboarding-guide")]
    GuideSaved(uuid::Uuid, Result<Guide, ()>),
    Next, Back, Close, /** A rename row: go to its new home. */ Go(super::Screen) }

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Step { #[default] Places, Style }

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind { #[default] Welcome, Rename }

#[derive(Default)]
pub(super) struct State {
    pub open: bool, step: Step, pub(super) kind: Kind,
    #[cfg(feature = "onboarding-guide")]
    pub(super) guide: Guide,
    #[cfg(feature = "onboarding-guide")]
    pub(super) saving: Option<uuid::Uuid>,
}

const DONE: &str = "onboarding-complete";
/// Marks a library whose splash was the rename one: its person is not a newcomer.
const RENAMED: &str = "onboarding-renamed";

impl State {
    /// Open on a library that has never finished the splash: the rename splash when it already
    /// holds chats from before.
    pub fn load(root: &Path, had_chats: bool) -> Self {
        let done = root.join(DONE).exists();
        let kind = if root.join(RENAMED).exists() || (!done && had_chats) { Kind::Rename } else { Kind::Welcome };
        Self {
            open: !done, step: Step::Places, kind,
            #[cfg(feature = "onboarding-guide")]
            guide: Guide::load(root).unwrap_or_default(),
            #[cfg(feature = "onboarding-guide")]
            saving: None,
        }
    }
}

/// The splash was seen to its end on this library, so the tray offers it again.
pub(super) fn completed(app: &Mercury) -> bool { app.library.as_ref().is_some_and(|library| library.root().join(DONE).exists()) }

/// Someone the first-time splash welcomed (not one the rename splash met), once it is done.
pub(super) fn newcomer(app: &Mercury) -> bool { completed(app) && app.onboarding.kind == Kind::Welcome }

pub(super) fn update(app: &mut Mercury, action: Action) -> iced::Task<Message> {
    match action {
        #[cfg(feature = "onboarding-guide")]
        Action::Guide(reply) => return reply_to_guide(app, reply),
        #[cfg(feature = "onboarding-guide")]
        Action::GuideSaved(request, result) => {
            if app.onboarding.saving == Some(request) {
                app.onboarding.saving = None;
                match result {
                    Ok(guide) => app.onboarding.guide = guide,
                    Err(()) => app.error(tr("Could not save guide progress. Try again.")),
                }
            }
        }
        Action::Next => app.onboarding.step = Step::Style,
        Action::Back => {
            close_picker(app);
            app.onboarding.step = Step::Places;
        }
        Action::Close => {
            close_picker(app);
            app.onboarding.open = false; app.onboarding.step = Step::Places;
            if let Some(library) = &app.library {
                let saved = library.with_profile_write(|root| {
                    std::fs::write(root.join(DONE), b"1\n")?;
                    if app.onboarding.kind == Kind::Rename { std::fs::write(root.join(RENAMED), b"1\n")?; }
                    Ok(())
                });
                if saved.is_err() { app.error(tr("Could not save guide progress. Try again.")); }
            }
            if app.screen == super::Screen::Chat {
                return iced::widget::operation::focus(super::COMPOSER_ID);
            }
        }
        Action::Go(screen) => {
            let _ = update(app, Action::Close);
            let navigate = app.update(Message::Navigate(screen));
            return if screen == super::Screen::Chat {
                navigate.chain(iced::widget::operation::focus(super::COMPOSER_ID))
            } else { navigate };
        }
    }
    iced::Task::none()
}

/// OLD_NAME_ALIASES: glyph, classic name, new name, its line, where it lives.
const RENAMED_PLACES: [(&str, &str, &str, &str, super::Screen); 5] = [
    ("comment-discussion", "Sessions", "Chats", "Each chat sits under the agent that ran it", super::Screen::Chat),
    ("robot", "Profiles", "Agents", "Your experts, with their settings and memory", super::Screen::Profiles),
    ("files", "Artifacts", "Library", "Everything your agents make", super::Screen::Artifacts),
    ("clock", "Cron jobs", "Routines", "Tasks that keep running on a schedule", super::Screen::Cron),
    ("remote", "Gateways", "Machines", "Where your agents run", super::Screen::Messaging),
];

/// Each renamed place's count, where the app knows it.
fn renamed_count(app: &Mercury, index: usize) -> Option<usize> {
    match index {
        0 => Some(app.sessions.len()),
        1 => Some(app.profiles.agents().len()).filter(|n| *n > 0),
        2 => app.artifacts.count(),
        3 => Some(app.scheduled.jobs().len()),
        _ => None,
    }
}

fn rename_body(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let mut rows = column![].spacing(0);
    for (index, (glyph, classic, current, line, screen)) in RENAMED_PLACES.into_iter().enumerate() {
        if index > 0 { rows = rows.push(container(Space::new().height(1).width(Fill)).style(move |_| ui::panel(p.ink(0.05), 0.0, None))); }
        let mut label = row![text(tr(classic)).size(14).font(ui::medium()), ui::icon("arrow-right", 12, p.muted), text(tr(current)).size(14).font(ui::medium())].spacing(8).align_y(Alignment::Center);
        if let Some(count) = renamed_count(app, index) { label = label.push(Space::new().width(Fill)).push(text(count.to_string()).size(12).color(p.ink(0.5))); }
        rows = rows.push(button(row![text((index + 1).to_string()).size(13).color(p.muted), ui::icon(glyph, 16, p.muted), column![label, text(tr(line)).size(13).color(p.muted)].spacing(2).width(Fill)].spacing(14).align_y(Alignment::Center))
            .width(Fill).padding([12, 16]).on_press(Message::Onboarding(Action::Go(screen)))
            .style(move |_, status| button::Style { background: matches!(status, button::Status::Hovered).then(|| p.ink(0.04).into()), text_color: p.foreground, ..Default::default() }));
    }
    column![
        row![text(tr("WELCOME BACK / WHAT MOVED")).size(11).font(ui::medium()).color(p.ink(0.6)),
            Space::new().width(Fill), super::appearance::language_picker(app)].align_y(Alignment::Center),
        column![text(tr("Mercury got a new look")).size(40).font(DISPLAY_FONT).line_height(1.1),
            text(tr("New names, familiar concepts. Select a row to find its new home.")).size(14).color(p.muted)].spacing(8),
        container(rows).width(Fill).style(move |_| ui::panel(p.ink(0.04), 4.0, Some(p.ink(0.06)))),
        text(tr("1–5 to open a row · ← → language · Enter or Esc to close")).size(12).color(p.ink(0.5)),
        row![Space::new().width(Fill), button(text(tr("Let’s get to work")).size(14).font(ui::medium())).padding([10, 18]).on_press(Message::Onboarding(Action::Close))],
    ].spacing(20).into()
}

/// FIRST_TIME_PLACES with their renamed nav names and copy.lines.
const PLACES: [(&str, &str, &str, &str); 4] = [
    ("comment-discussion", "Chats", "Don’t just ask, assign.", "e.g. “research my 5 biggest competitors, compare their pricing, cite sources”"),
    ("hubot", "Agents", "A team of experts. Each one gets smarter over time.", "e.g. a research agent that knows your industry"),
    ("watch", "Scheduled jobs", "Set it once. Mercury keeps checking.", "e.g. a table for 2 opening up, a sold-out item back in stock"),
    ("files", "Library", "Everything your agents make, in one place.", "e.g. every brief, report and doc it made, from every chat"),
];

#[cfg(feature = "onboarding-guide")]
fn guide_available(app: &Mercury) -> bool {
    app.library.is_some() && !app.chat.is_remote() && app.connections.config.mode == crate::connections::Mode::Local
}

#[cfg(feature = "onboarding-guide")]
fn reply_to_guide(app: &mut Mercury, reply: Reply) -> iced::Task<Message> {
    let Some(library) = app.library.as_ref() else { return iced::Task::none() };
    if !guide_available(app) || app.onboarding.saving.is_some() { return iced::Task::none(); }
    let library = library.clone();
    let guide = app.onboarding.guide;
    let request = uuid::Uuid::new_v4();
    app.onboarding.saving = Some(request);
    let focus = if reply == Reply::Start {
        app.screen = super::Screen::Chat;
        update(app, Action::Close)
    } else { iced::Task::none() };
    let save = iced::Task::perform(async move {
        tokio::task::spawn_blocking(move || library.with_profile_write(|root| Ok(guide.apply(root, reply)?)))
            .await.map_err(|_| ())?.map_err(|_| ())
    }, move |result| Message::Onboarding(Action::GuideSaved(request, result)));
    iced::Task::batch([focus, save])
}

#[cfg(feature = "onboarding-guide")]
pub(super) fn guide_panel(app: &Mercury) -> Option<Element<'_, Message>> {
    if !guide_available(app) { return None; }
    let line = app.onboarding.guide.line()?;
    let p = ui::palette(app.dark);
    let mut replies = row![].spacing(6);
    for (index, &(label, action)) in line.replies.iter().chain(&[("Skip guide", Reply::Skip)]).enumerate() {
        let shortcut = if action == Reply::Skip { "S" } else if index == 0 { "A" } else { "B" };
        let caption = if app.onboarding.open { format!("{shortcut} · {}", tr(label)) } else { tr(label).to_owned() };
        replies = replies.push(button(text(caption).size(12))
            .on_press_maybe(app.onboarding.saving.is_none().then_some(Message::Onboarding(Action::Guide(action)))));
    }
    Some(container(column![text(tr(line.text)).size(14), replies].spacing(8)).width(Fill).padding(12)
        .style(move |_| ui::panel(p.ink(0.04), 6.0, Some(p.border))).into())
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let eyebrow = |label: &'static str| text(label.to_uppercase()).size(11).font(ui::medium()).color(p.ink(0.6));
    let title = |label: &'static str| text(label).size(40).font(DISPLAY_FONT).line_height(1.1);
    let subtitle = |label: &'static str| text(label).size(14).color(p.muted);
    let action = |label: &'static str, message: Message| button(text(label).size(14).font(ui::medium())).padding([10, 18]).on_press(message);
    let card = |content: Element<'static, Message>| container(content).width(Fill).style(move |_| ui::panel(p.ink(0.04), 4.0, Some(p.ink(0.06))));
    let body: Element<'_, Message> = if app.onboarding.kind == Kind::Rename { rename_body(app) } else { match app.onboarding.step {
        Step::Places => {
            let mut places = column![].spacing(0);
            for (index, (glyph, name, line, example)) in PLACES.iter().enumerate() {
                if index > 0 { places = places.push(container(Space::new().height(1).width(Fill)).style(move |_| ui::panel(p.ink(0.05), 0.0, None))); }
                places = places.push(container(row![ui::icon(glyph, 16, p.muted),
                    column![text(tr(*name)).size(14).font(ui::medium()), text(tr(*line)).size(13).color(p.muted), text(tr(*example)).size(12).color(p.ink(0.5))].spacing(2)]
                    .spacing(14).align_y(Alignment::Start)).padding([12, 16]));
            }
            column![
                row![eyebrow("Mercury"), Space::new().width(Fill), super::appearance::language_picker(app)]
                    .align_y(Alignment::Center),
                column![title(tr("Welcome to Mercury")), subtitle(tr("Give it a task. It learns how you work and keeps going while you’re away."))].spacing(8),
                card(places.into()),
                column![text(tr("Select your style")).size(15).font(ui::medium()), text(tr("Theme and choose your Mercury artwork.")).size(13).color(p.muted)].spacing(4),
                row![text(tr("← → language · Enter to continue")).size(12).color(p.muted), Space::new().width(Fill), action(tr("Make it yours"), Message::Onboarding(Action::Next))],
            ].spacing(20).into()
        }
        Step::Style => column![
            row![eyebrow(tr("Your Mercury")), Space::new().width(Fill),
                button(row![ui::icon("arrow-left", 12, p.muted), text(tr("Back")).size(12).color(p.muted)].spacing(4).align_y(Alignment::Center))
                    .padding([2, 4]).style(ui::quiet_button).on_press(Message::Onboarding(Action::Back))].align_y(Alignment::Center),
            column![title(tr("Make it yours")), subtitle(tr("Give it a task. It learns how you work and keeps going while you’re away."))].spacing(8),
            super::appearance::make_it_yours(app),
            column![text(tr("Ready to get started?")).size(15).font(ui::medium()), text(tr("Find this again in the command palette.")).size(13).color(p.muted)].spacing(4),
            row![text(tr("← → theme · Backspace to go back · Enter to finish")).size(12).color(p.muted), Space::new().width(Fill), action(tr("Let’s get to work"), Message::Onboarding(Action::Close))],
        ].spacing(20).into(),
    } };
    #[cfg(feature = "onboarding-guide")]
    let body: Element<'_, Message> = if !guide_available(app) { body } else if let Some(panel) = guide_panel(app) {
        column![panel, body].spacing(8).into()
    } else {
        let caption = format!("G · {}", tr(app.onboarding.guide.start_label()));
        column![body, button(text(caption).size(13)).style(ui::quiet_button)
            .on_press_maybe(app.onboarding.saving.is_none().then_some(Message::Onboarding(Action::Guide(Reply::Start))))].spacing(8).into()
    };
    let panel = container(super::settings::quiet_scroll(container(body).padding(Padding { top: 40.0, right: 40.0, bottom: 40.0, left: 40.0 }).max_width(640)))
        .max_width(640).max_height(720)
        .style(move |_| ui::panel(p.background, 8.0, Some(p.ink(0.08))));
    let card = opaque(container(panel).center_x(Fill).center_y(Fill).width(Fill).height(Fill)
        .style(|_| iced::widget::container::Style { background: Some(Color { a: 0.45, ..Color::BLACK }.into()), ..Default::default() }));
    with_keys(app, card)
}

fn with_keys<'a>(app: &'a Mercury, card: Element<'a, Message>) -> Element<'a, Message> {
    // These overlays handle uncaptured navigation keys through the window listener.
    if keyboard_overlay(app) { return card; }
    let keys = keys::Keys { active: !dialog_open(app), action: |key: &keyboard::Key| shortcut(app, key.as_ref()) };
    iced::widget::stack![Element::new(keys), card].into()
}

fn keyboard_overlay(app: &Mercury) -> bool {
    app.commands.is_open() || app.models.picker || app.reasoning.anchor.is_some()
        || (app.screen == crate::Screen::Artifacts && app.artifacts.portal_lightbox().is_some())
}

fn dialog_open(app: &Mercury) -> bool {
    app.tray.open || app.usage_stats.dialog || app.bot_screen.live_open() || app.tls_prompt.is_some()
}

pub(super) fn unobstructed(app: &Mercury) -> bool {
    app.onboarding.open && !dialog_open(app) && !keyboard_overlay(app)
}

fn editing_color(app: &Mercury) -> bool {
    app.onboarding.step == Step::Style && (app.color_picker.is_open(Which::Accent) || app.color_picker.is_open(Which::Background))
}

fn close_picker(app: &mut Mercury) {
    if editing_color(app) {
        let _ = crate::color_picker::update(app, crate::color_picker::Action::Close);
    }
}

pub(super) fn escape(app: &mut Mercury, event: keyboard::Event) -> iced::Task<Message> {
    if matches!(event, keyboard::Event::KeyPressed { repeat: true, .. }) {
        return iced::Task::none();
    }
    if editing_color(app) {
        app.update(Message::ColorPicker(crate::color_picker::Action::Close))
    } else {
        app.update(Message::Onboarding(Action::Close))
    }
}

fn shortcut(app: &Mercury, key: keyboard::Key<&str>) -> Option<Message> {
    use keyboard::{Key, key::Named};
    let rename = app.onboarding.kind == Kind::Rename;
    let style = !rename && app.onboarding.step == Step::Style;
    if editing_color(app) {
        return None;
    }
    #[cfg(feature = "onboarding-guide")]
    if let Key::Character(c) = &key && guide_available(app) && app.onboarding.saving.is_none() {
        let line = app.onboarding.guide.line();
        let action = match (c.to_ascii_lowercase().as_str(), line.as_ref()) {
            ("g", None) => Some(Reply::Start),
            ("s", Some(_)) => Some(Reply::Skip),
            ("a", Some(line)) => line.replies.first().map(|r| r.1),
            ("b", Some(line)) => line.replies.get(1).map(|r| r.1),
            _ => None,
        };
        if let Some(reply) = action { return Some(Message::Onboarding(Action::Guide(reply))); }
    }
    match key {
        Key::Named(Named::Enter) => Some(Message::Onboarding(if style || rename { Action::Close } else { Action::Next })),
        Key::Named(Named::Backspace) if style => Some(Message::Onboarding(Action::Back)),
        Key::Character(digit) if rename => {
            let index = digit.parse::<usize>().ok()?.checked_sub(1)?;
            let (_, _, _, _, screen) = *RENAMED_PLACES.get(index)?;
            Some(Message::Onboarding(Action::Go(screen)))
        }
        Key::Named(direction @ (Named::ArrowLeft | Named::ArrowRight)) => {
            let prefs = &app.appearance.preferences;
            let forward = direction == Named::ArrowRight;
            let change = if style {
                appearance::Action::Mode(adjacent(&[Mode::Light, Mode::Dark, Mode::System], prefs.mode, forward))
            } else {
                appearance::Action::Language(adjacent(&appearance::language_choices(), prefs.language, forward))
            };
            Some(Message::Appearance(change))
        }
        _ => None,
    }
}

fn adjacent<T: Copy + Eq>(choices: &[T], current: T, forward: bool) -> T {
    let at = choices.iter().position(|&item| item == current).unwrap_or_default();
    let offset = if forward { 1 } else { choices.len() - 1 };
    choices[(at + offset) % choices.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::widget::stack;
    use iced_core::{Event, Point, Rectangle, clipboard, mouse, renderer::Headless, widget::{Id, Operation}};

    struct LabelBounds<'a> { label: &'a str, bounds: Option<Rectangle> }
    impl Operation for LabelBounds<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, value: &str) {
            if value == self.label { self.bounds = Some(bounds); }
        }
    }

    fn click(app: &Mercury, renderer: &mut iced::Renderer, label: Option<&str>) -> Vec<Message> {
        let background = button(Space::new()).width(Fill).height(Fill)
            .on_press(Message::Navigate(super::super::Screen::Provider));
        let mut layers = stack![background].width(Fill).height(Fill);
        if app.onboarding.open { layers = layers.push(view(app)); }
        let mut ui = iced_runtime::UserInterface::build(layers, iced::Size::new(1220.0, 800.0),
            iced_runtime::user_interface::Cache::new(), renderer);
        let point = if let Some(label) = label {
            let mut found = LabelBounds { label, bounds: None };
            ui.operate(renderer, &mut found);
            found.bounds.expect("the splash action is visible").center()
        } else { Point::new(12.0, 12.0) };
        let mut messages = Vec::new();
        let _ = ui.update(&[
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ], mouse::Cursor::Available(point), renderer, &mut clipboard::Null, &mut messages);
        messages
    }

    #[test]
    fn splash_dims_the_background_without_hiding_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (app, _boot) = Mercury::new();
            let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                super::super::appearance::UI_FONT,
                16.into(),
                None,
            ))
            .unwrap();
            let mut tree = iced_runtime::UserInterface::build(
                view(&app),
                iced::Size::new(1220.0, 800.0),
                Default::default(),
                &mut renderer,
            );
            tree.draw(
                &mut renderer,
                &ui::theme_for(false),
                &Default::default(),
                mouse::Cursor::Unavailable,
            );
            let pixels =
                Headless::screenshot(&mut renderer, iced::Size::new(1220, 800), 1.0, Color::WHITE);
            let corner = &pixels[..4];
            assert_eq!(corner[0], corner[1]);
            assert_eq!(corner[1], corner[2]);
            assert!(
                (1..255).contains(&corner[0]),
                "expected a translucent black backdrop over white, got {corner:?}"
            );
        });
    }

    #[test]
    fn language_switch_changes_live_splash_and_keeps_draft_and_command_ids() {
        use crate::{appearance::{Action as Appearance, InterfaceLanguage}, i18n::Language};
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                crate::appearance::UI_FONT, 16.into(), Some("tiny-skia"))).unwrap();
            app.onboarding.kind = Kind::Welcome;
            app.onboarding.open = true;
            app.composer = iced::widget::text_editor::Content::with_text("Settings 简体 繁體");
            for (language, button, search, description) in [
                (Language::Simplified, "个性化设置", "/压缩", "压缩当前对话的上下文"),
                (Language::Traditional, "個人化設定", "/壓縮", "壓縮目前對話的上下文"),
                (Language::English, "Make it yours", "/compact", "Compress this conversation context"),
            ] {
                let draft = app.composer.text();
                app.voice.wake_listening = true;
                app.voice.preferences.wake_word = true;
                app.voice.preferences.locale = if language == Language::Traditional { "zh-CN".into() } else { String::new() };
                let _ = app.update(Message::Appearance(Appearance::Language(InterfaceLanguage(Some(language)))));
                assert_eq!(app.voice.wake_listening, language == Language::Traditional);
                assert!(app.voice.preferences.wake_word, "changing language must preserve the wake preference");
                assert_eq!(app.composer.text(), draft);
                assert!(matches!(click(&app, &mut renderer, Some(button)).as_slice(),
                    [Message::Onboarding(Action::Next)]));
                app.composer = iced::widget::text_editor::Content::with_text(search);
                let labels = crate::interaction_tests::element_texts(crate::slash::popup(&app).unwrap());
                assert!(labels.iter().any(|s| s == "/compress"));
                assert!(labels.iter().any(|s| s == description));
                assert!(!labels.iter().any(|s| s == "/agents"));
            }
            // ASCII prefixes only match command names and aliases.
            app.composer = iced::widget::text_editor::Content::with_text("/context");
            assert!(!crate::slash::items(&app).iter().any(|item| item.name == "/compress"));
        });
    }

    #[test]
    fn splash_blocks_background_clicks_and_keeps_its_own_actions() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                super::super::appearance::UI_FONT, 16.into(), None)).unwrap();
            app.onboarding.open = false;
            assert!(matches!(click(&app, &mut renderer, None).as_slice(),
                [Message::Navigate(super::super::Screen::Provider)]));
            app.onboarding.open = true;
            for kind in [Kind::Welcome, Kind::Rename] {
                app.onboarding.kind = kind;
                assert!(click(&app, &mut renderer, None).is_empty(), "the backdrop consumes the click");
                let action = if kind == Kind::Welcome { "Make it yours" } else { "Let’s get to work" };
                let messages = click(&app, &mut renderer, Some(action));
                assert!(matches!(messages.as_slice(), [Message::Onboarding(_)]));
            }
            app.onboarding.kind = Kind::Welcome;
            let _ = update(&mut app, Action::Next);
            assert!(click(&app, &mut renderer, None).is_empty());
            assert!(matches!(click(&app, &mut renderer, Some("Back")).as_slice(),
                [Message::Onboarding(Action::Back)]));
            assert!(matches!(click(&app, &mut renderer, Some("Let’s get to work")).as_slice(),
                [Message::Onboarding(Action::Close)]));
            let _ = update(&mut app, Action::Close);
            assert!(matches!(click(&app, &mut renderer, None).as_slice(),
                [Message::Navigate(super::super::Screen::Provider)]));
        });
    }
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;
    use crate::{COMPOSER_ID, Screen, appearance::InterfaceLanguage, i18n::Language, onboarding};
    use iced::{Event, Renderer, Size, mouse, advanced::{clipboard, input_method, renderer::Headless, widget::{Id, operation::focusable}},
        keyboard::{Key, key::{Named, NativeCode, Physical}}};

    fn press(key: Key) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(), modified_key: key, physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(), text: None, repeat: false,
        })
    }

    #[test]
    fn a_welcome_key_cannot_type_or_send_in_the_composer_below_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            app.onboarding.kind = Kind::Welcome;
            app.onboarding.step = Step::Style;
            app.composer = iced::widget::text_editor::Content::with_text("Unsent");
            let mut renderer = iced::futures::executor::block_on(
                Renderer::new(appearance::UI_FONT, 14.into(), Some("tiny-skia"))
            ).unwrap();
            let release = Event::Keyboard(keyboard::Event::KeyReleased {
                key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
                physical_key: Physical::Unidentified(NativeCode::Unidentified),
                location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
            });
            let mut repeat = press(Key::Named(Named::Enter));
            if let Event::Keyboard(keyboard::Event::KeyPressed { repeat, .. }) = &mut repeat { *repeat = true; }
            let mut typed = press(Key::Character("a".into()));
            if let Event::Keyboard(keyboard::Event::KeyPressed { text, .. }) = &mut typed { *text = Some("a".into()); }
            let events = [
                Event::InputMethod(input_method::Event::Commit("中文".into())), typed,
                release.clone(), press(Key::Named(Named::Enter)), repeat,
            ];
            for covered in [false, true] {
                app.usage_stats.dialog = covered;
                let mut messages = Vec::new();
                let mut ui = iced_runtime::UserInterface::build(
                    iced::widget::stack![app.composer_view(), onboarding::view(&app)],
                    Size::new(1200.0, 800.0), Default::default(), &mut renderer,
                );
                ui.operate(&renderer, &mut focusable::focus(Id::new(COMPOSER_ID)));
                let _ = ui.update(&events, mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
                assert!(messages.is_empty(), "held Enter must not dismiss the card or submit a draft");
                let _ = ui.update(std::slice::from_ref(&release), mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
                if covered {
                    assert!(messages.is_empty(), "the higher dialog owns the keyboard");
                } else {
                    assert!(matches!(messages.as_slice(), [Message::Onboarding(Action::Close)]), "{messages:?}");
                }
            }
        });
    }

    #[test]
    fn escape_closes_welcome_above_a_recording_without_cancelling_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.recording = true;
            app.onboarding.open = true;
            let Event::Keyboard(esc) = press(Key::Named(Named::Escape)) else { unreachable!() };
            let _ = app.dispatch_keyboard(esc, iced::event::Status::Captured, iced::window::Id::unique());
            assert!(!app.onboarding.open);
            assert!(app.voice.recording);
        });
    }

    fn press_escape(app: &mut Mercury) {
        let Event::Keyboard(esc) = press(Key::Named(Named::Escape)) else { unreachable!() };
        let _ = app.dispatch_keyboard(esc, iced::event::Status::Ignored, iced::window::Id::unique());
    }

    #[test]
    fn escape_closes_each_keyboard_overlay_before_welcome() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            let _ = app.update(Message::OpenCommands);
            assert!(app.commands.is_open());
            press_escape(&mut app);
            assert!(!app.commands.is_open() && app.onboarding.open);

            app.models.picker = true;
            press_escape(&mut app);
            assert!(!app.models.picker && app.onboarding.open);

            app.reasoning.anchor = Some(iced::Rectangle::default());
            press_escape(&mut app);
            assert!(app.reasoning.anchor.is_none() && app.onboarding.open);
            press_escape(&mut app);
            assert!(!app.onboarding.open);
        });
    }

    #[test]
    fn a_pending_certificate_dialog_blocks_welcome_escape() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            let root = tempfile::tempdir().unwrap();
            let origin = "https://gateway.test:6969";
            crate::tls_trust::save_pending(root.path(), origin, "ab:cd", &[1, 2, 3, 4]).unwrap();
            app.tls_prompt = crate::tls_prompt::load(root.path(), origin);
            assert!(app.tls_prompt.is_some());
            let Event::Keyboard(esc) = press(Key::Named(Named::Escape)) else { unreachable!() };
            let _ = app.dispatch_keyboard(esc, iced::event::Status::Captured, iced::window::Id::unique());
            assert!(app.onboarding.open);
        });
    }

    #[test]
    fn escape_closes_the_library_lightbox_then_welcome_before_the_preview() {
        use crate::artifacts::{self, PortalMsg};
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.artwork = Some(crate::shell_art::Artwork::Ascend);
            let _ = update(&mut app, Action::Close);
            crate::screens::seed_library(&app);
            app.artifacts.load_now(app.library.as_ref().unwrap());
            let _ = app.update(Message::Navigate(Screen::Artifacts));
            app.artifacts.portal_settle();
            let page = |app: &mut Mercury, message| {
                let _ = app.update(Message::Artifacts(artifacts::Message::Portal(message)));
                app.artifacts.portal_settle();
            };
            page(&mut app, PortalMsg::Tab(artifacts::Filter::Images));
            let first = app.artifacts.first_image().unwrap();
            page(&mut app, PortalMsg::View(first));
            page(&mut app, PortalMsg::Enlarge);
            assert!(app.artifacts.portal_lightbox().is_some());

            app.onboarding.open = true;
            let shows_image = |app: &Mercury| {
                let tree = crate::interaction_tests::accessibility_tests::window(app, crate::COMPOSER_ID);
                tree.nodes.iter().any(|(_, node)| node.value() == Some(crate::i18n::tr("Open chat")))
            };
            assert!(shows_image(&app));
            press_escape(&mut app);
            assert!(!shows_image(&app));
            assert!(app.artifacts.portal_lightbox().is_none() && app.onboarding.open);
            press_escape(&mut app);
            assert!(!app.onboarding.open);
            assert_eq!(app.screen, Screen::Artifacts);
        });
    }

    #[test]
    fn leaving_style_closes_the_picker_and_only_chat_gets_composer_focus() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            app.onboarding.kind = Kind::Welcome;
            let _ = update(&mut app, Action::Next);
            let _ = app.update(Message::ColorPicker(crate::color_picker::Action::Open(Which::Background)));
            assert!(app.color_picker.is_open(Which::Background));
            let _ = update(&mut app, Action::Back);
            assert!(!app.color_picker.is_open(Which::Background));

            app.screen = Screen::Chat;
            assert!(update(&mut app, Action::Close).units() > 0);
            app.onboarding.open = true;
            app.screen = Screen::Provider;
            assert_eq!(update(&mut app, Action::Close).units(), 0);
        });
    }

    #[cfg(feature = "onboarding-guide")]
    #[test]
    fn onboarding_guide_shortcuts_belong_to_the_visible_local_guide() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            app.composer = iced::widget::text_editor::Content::with_text("Draft");
            let key = |app: &Mercury, c| shortcut(app, Key::Character(c));
            assert!(matches!(key(&app, "g"), Some(Message::Onboarding(Action::Guide(Reply::Start)))));
            let labels = |app: &Mercury| crate::interaction_tests::element_texts(view(app));
            let start = format!("G · {}", tr("Start guide"));
            assert!(labels(&app).contains(&start));
            let root = app.library.as_ref().unwrap().root();
            app.onboarding.guide = Guide::default().apply(root, Reply::Start).unwrap();
            let visible = labels(&app);
            for (key, label) in [("A", "Ask a question"), ("B", "Work with a file"), ("S", "Skip guide")] {
                assert!(visible.contains(&format!("{key} · {}", tr(label))));
            }
            for (c, expected) in [("A", Reply::Chat), ("b", Reply::Files), ("s", Reply::Skip)] {
                assert!(matches!(key(&app, c), Some(Message::Onboarding(Action::Guide(action))) if action == expected));
            }
            let _ = reply_to_guide(&mut app, Reply::Chat);
            let pending = app.onboarding.saving.unwrap();
            let _ = reply_to_guide(&mut app, Reply::Skip);
            assert_eq!(app.onboarding.saving, Some(pending));
            let _ = update(&mut app, Action::GuideSaved(pending, Ok(Guide::default())));
            app.connections.config.mode = crate::connections::Mode::Remote;
            assert!(key(&app, "a").is_none());
            assert!(!labels(&app).contains(&start));
            let _ = reply_to_guide(&mut app, Reply::Start);
            assert!(app.onboarding.saving.is_none());
            assert_eq!(app.composer.text(), "Draft");
        });
    }

    #[cfg(feature = "onboarding-guide")]
    #[test]
    fn onboarding_guide_start_cannot_dismiss_welcome_for_a_reused_name() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let registry = app.library.as_ref().unwrap().registry().unwrap();
            let home = registry.create_profile("work").unwrap().path;
            app.library = Some(mercury_library::Library::open(&home).unwrap());
            app.onboarding.open = true;
            app.onboarding.kind = Kind::Rename;
            registry.rename_profile("work", "office").unwrap();
            registry.create_profile("work").unwrap();
            let _ = update(&mut app, Action::Guide(Reply::Start));
            assert!(!app.onboarding.open);
            assert!(!home.join(DONE).exists());
            assert!(!home.join(RENAMED).exists());
        });
    }

    #[test]
    fn welcome_keys_follow_the_visible_page_and_preserve_the_draft() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = true;
            app.onboarding.kind = Kind::Welcome;
            app.appearance.preferences.language = InterfaceLanguage(None);
            app.appearance.preferences.mode = Mode::System;
            app.composer = iced::widget::text_editor::Content::with_text("Unsent");
            app.usage_stats.dialog = true;
            let Event::Keyboard(mut esc) = press(Key::Named(Named::Escape)) else { unreachable!() };
            let _ = app.dispatch_keyboard(esc.clone(), iced::event::Status::Captured, iced::window::Id::unique());
            assert!(!app.usage_stats.dialog && app.onboarding.open);
            assert!(shortcut(&app, Key::Named(Named::Backspace)).is_none());
            assert!(shortcut(&app, Key::Character("4")).is_none());
            let key = |app: &mut Mercury, name| {
                let message = shortcut(app, Key::Named(name)).unwrap();
                let _ = app.update(message);
            };
            key(&mut app, Named::ArrowLeft);
            assert_eq!(app.appearance.preferences.language.0, Some(Language::Traditional));
            key(&mut app, Named::ArrowRight);
            assert_eq!(app.appearance.preferences.language.0, None);
            key(&mut app, Named::Enter);
            key(&mut app, Named::ArrowRight);
            assert_eq!(app.appearance.preferences.mode, Mode::Light);
            let _ = app.update(Message::ColorPicker(crate::color_picker::Action::Open(Which::Accent)));
            assert!(shortcut(&app, Key::Named(Named::Enter)).is_none());
            let _ = app.dispatch_keyboard(esc.clone(), iced::event::Status::Captured, iced::window::Id::unique());
            if let keyboard::Event::KeyPressed { repeat, .. } = &mut esc { *repeat = true; }
            let _ = app.dispatch_keyboard(esc, iced::event::Status::Captured, iced::window::Id::unique());
            assert!(app.onboarding.open && !editing_color(&app));
            key(&mut app, Named::Backspace);
            assert!(app.onboarding.step == Step::Places);
            key(&mut app, Named::Enter);
            key(&mut app, Named::Enter);
            assert!(!app.onboarding.open);
            assert_eq!(app.composer.text(), "Unsent");
            app.onboarding.kind = Kind::Rename;
            app.onboarding.open = true;
            assert!(matches!(shortcut(&app, Key::Character("4")), Some(Message::Onboarding(Action::Go(Screen::Cron)))));
            assert!(shortcut(&app, Key::Character("0")).is_none());
            assert!(shortcut(&app, Key::Character("6")).is_none());
            let task = update(&mut app, Action::Go(Screen::Chat));
            assert!(task.units() > 0);
            assert!(!app.onboarding.open);
            assert_eq!(app.screen, Screen::Chat);
        });
    }
}
