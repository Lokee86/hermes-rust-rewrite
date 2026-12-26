//! The rail's bell and its tray (discovery/notification-tray.tsx, tray-items.tsx, Figma E6
//! 18677:29931): what the app has to tell you, one row per item in one card, then the introduction's
//! way back and Mark all read. A dot on the bell while an item has news you have not seen; opening
//! the tray sees it, and the rows that were new say so until it closes or Mark all read clears them.
//! A row's × clears it until it has news again. Seen and cleared news are kept in the data folder.
//!
//! Of upstream's items the native app has three: an update the About page found, the first-time
//! introduction once it has been seen, a check-in that was dismissed unanswered, and the usage-stats
//! question until it has an answer. The hosted Portal's sign up and the browser reload have no
//! counterpart here.
use crate::i18n::tr;
use super::{Mercury, Message, Session, onboarding, settings, updates};
use crate::appearance::{DISPLAY_FONT, text};
use crate::portal_shell::{mono, roles};
use crate::ui::{icon, medium};
use iced::{
    Alignment, Border, Color, Element, Fill, Padding, Shadow, Task, Vector,
    widget::{Space, button, column, container, mouse_area, row, stack, tooltip},
};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, HashSet}, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Item { AppUpdate, Introduction, CheckIn, UsageStats }

impl Item {
    const ALL: [Self; 4] = [Self::AppUpdate, Self::Introduction, Self::CheckIn, Self::UsageStats];
    fn id(self) -> &'static str { match self { Self::AppUpdate => "app-update", Self::Introduction => "first-time-splash", Self::CheckIn => "check-in", Self::UsageStats => "usage-stats" } }
}

#[derive(Clone, Debug)]
pub(super) enum Action { Toggle, Close, Run(Item), Clear(Item), MarkAllRead, /** A press on the tray itself, which keeps it open. */ Hold }

/// What has been seen and cleared, by item id: the news each was at.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    seen: BTreeMap<String, String>,
    #[serde(default)]
    cleared: BTreeMap<String, String>,
}

#[derive(Default)]
pub(super) struct State {
    pub open: bool,
    /// What was new when the tray opened: seeing it clears the bell, not the rows' marks.
    new_on_open: HashSet<Item>,
    saved: Saved,
}

fn path() -> Option<PathBuf> { Session::default_dir().ok().map(|dir| dir.join("notification-tray.json")) }

impl State {
    pub fn load() -> Self {
        let saved = path().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { saved, ..Self::default() }
    }
    fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(folder) = path.parent() && std::fs::create_dir_all(folder).is_ok()
            && let Ok(file) = tempfile::NamedTempFile::new_in(folder)
            && serde_json::to_writer(file.as_file(), &self.saved).is_ok() {
            let _ = file.persist(path);
        }
    }
}

/// Each item's news while it has any: a newer update is news again.
fn news(app: &Mercury, item: Item) -> Option<String> {
    match item {
        Item::AppUpdate => app.updates.update.as_ref().map(|update| update.version.clone()),
        Item::Introduction => (!app.onboarding.open && onboarding::completed(app)).then(|| "v1".to_owned()),
        // The check-in Dismiss put away, until it is answered.
        Item::CheckIn => super::starter::check_in_reopenable(app).then(|| "v1".to_owned()),
        // The usage-stats question, until it has an answer.
        Item::UsageStats => (app.usage_stats.unanswered() && onboarding::completed(app)).then(|| "v1".to_owned()),
    }
}

/// The rows the tray lists, in order: items with news the person has not cleared.
fn listed(app: &Mercury) -> Vec<(Item, String)> {
    Item::ALL.into_iter().filter_map(|item| {
        let news = news(app, item)?;
        (app.tray.saved.cleared.get(item.id()) != Some(&news)).then_some((item, news))
    }).collect()
}

fn unseen(app: &Mercury) -> HashSet<Item> {
    listed(app).into_iter().filter(|(item, news)| app.tray.saved.seen.get(item.id()) != Some(news)).map(|(item, _)| item).collect()
}

/// The dot on the bell.
pub(super) fn has_news(app: &Mercury) -> bool { !unseen(app).is_empty() }

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    match action {
        Action::Toggle if app.tray.open => app.tray.open = false,
        Action::Toggle => {
            app.tray.new_on_open = unseen(app);
            for (item, news) in listed(app) { app.tray.saved.seen.insert(item.id().into(), news); }
            app.tray.save();
            app.tray.open = true;
        }
        Action::Close => app.tray.open = false,
        Action::MarkAllRead => app.tray.new_on_open.clear(),
        Action::Hold => {}
        Action::Clear(item) => {
            if let Some(news) = news(app, item) {
                app.tray.saved.cleared.insert(item.id().into(), news);
                app.tray.save();
            }
            app.tray.new_on_open.remove(&item);
        }
        Action::Run(item) => {
            app.tray.open = false;
            return match item {
                // About shows the update; the download starts at once, as upstream's Update does.
                Item::AppUpdate => {
                    app.portal_connected = mercury_engine::portal::is_available();
                    Task::batch([
                        app.update(Message::SettingsView(settings::View::About)),
                        app.update(Message::Updates(updates::Action::Download)),
                    ])
                }
                Item::Introduction => { app.onboarding.open = true; Task::none() }
                Item::CheckIn => app.update(Message::Starter(super::starter::Action::CheckInReopen)),
                Item::UsageStats => app.update(Message::UsageStats(super::usage_stats::Action::Review)),
            };
        }
    }
    Task::none()
}

/// The rail's bell: the tray's trigger, with the news dot.
pub(super) fn bell<'a>(app: &Mercury, face: Element<'a, Message>) -> Element<'a, Message> {
    if !has_news(app) { return face; }
    let (brand, ring) = (crate::shell_art::accent().fill(), roles::sidebar(app.dark));
    let dot = container(Space::new().width(8).height(8)).style(move |_| container::Style {
        background: Some(brand.into()), border: Border { radius: 4.0.into(), width: 1.5, color: ring }, ..Default::default()
    });
    stack![face, container(dot).width(Fill).align_right(Fill).padding(Padding { top: 5.0, right: 5.0, ..Padding::ZERO })].into()
}

/// One row (TrayCard): the glyph, the title with its New badge and its line, the action with its
/// chevron, then the × that clears it.
fn card<'a>(item: Item, unseen: bool, renamed: bool, dark: bool) -> Element<'a, Message> {
    let (glyph, title, line, action) = match item {
        Item::AppUpdate => ("zap", tr("Update available"), tr("Install when you’re ready"), tr("Update")),
        Item::Introduction if renamed => ("sparkle", tr("Mercury got a new look"), tr("New names, familiar concepts."), tr("Open")),
        Item::Introduction => ("sparkle", tr("Meet Mercury"), tr("See what your agent can do."), tr("Open")),
        Item::UsageStats => ("graph-line", tr("Share usage stats?"), tr("Help improve Mercury. Your chats and files are never shared."), tr("Review")),
        Item::CheckIn => ("comment-discussion", tr("How’s Mercury going so far?"), tr("Keep going with what works, or try something new."), tr("Open")),
    };
    let mut heading = row![text(title).size(14).color(roles::ink(dark, 0.95))].spacing(8).align_y(Alignment::Center);
    if unseen {
        let brand = crate::shell_art::accent().fill();
        heading = heading.push(container(text(tr("New")).size(10).font(medium()).color(Color::WHITE)).padding([1, 6])
            .style(move |_| crate::ui::panel(brand, 3.0, None)));
    }
    let run = button(row![text(action).size(13).font(medium()), icon("chevron-right", 11, roles::ink(dark, 0.7))].spacing(3).align_y(Alignment::Center))
        .padding([4, 6]).on_press(Message::Tray(Action::Run(item)))
        .style(move |_, status| button::Style { background: matches!(status, button::Status::Hovered).then(|| roles::ink(dark, 0.06).into()),
            text_color: roles::ink(dark, 0.95), border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() });
    let clear = tooltip(button(container(icon("close", 11, roles::ink(dark, 0.55))).center_x(22).center_y(22)).padding(0)
        .on_press(Message::Tray(Action::Clear(item)))
        .style(move |_, status| button::Style { background: matches!(status, button::Status::Hovered).then(|| roles::ink(dark, 0.07).into()),
            border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }), text(tr("Dismiss")).size(11), tooltip::Position::Top);
    row![
        icon(glyph, 16, roles::ink(dark, 0.6)),
        column![heading, text(line).size(12).color(roles::ink(dark, 0.55))].spacing(3).width(Fill),
        run, clear,
    ].spacing(16).align_y(Alignment::Center).padding([12, 0]).into()
}

#[test]
fn introduction_distinguishes_an_upgrade_from_a_fresh_install() {
    for (renamed, title) in [(true, "Mercury got a new look"), (false, "Meet Mercury")] {
        let labels = crate::interaction_tests::element_texts(card(Item::Introduction, false, renamed, false));
        assert!(labels.iter().any(|label| label == title), "{labels:?}");
    }
}

/// The open tray, beside the bell; a press anywhere else closes it.
pub(super) fn popover(app: &Mercury, left: f32, bottom: f32) -> Option<Element<'_, Message>> {
    if !app.tray.open { return None; }
    let dark = app.dark;
    let rows = listed(app);
    let mut body = column![container(text(tr("Notifications & updates")).size(30).font(DISPLAY_FONT).line_height(1.1)).padding([0, 16])].spacing(24);
    if rows.is_empty() {
        body = body.push(container(text(tr("Nothing new right now.")).size(13).color(roles::ink(dark, 0.7))).padding([0, 16]));
    } else {
        let mut list = column![];
        for (index, (item, _)) in rows.iter().enumerate() {
            if index > 0 { list = list.push(container(Space::new().height(1)).width(Fill).style(move |_| crate::ui::panel(roles::ink(dark, 0.08), 0.0, None))); }
            list = list.push(card(*item, app.tray.new_on_open.contains(item), app.onboarding.kind == onboarding::Kind::Rename, dark));
        }
        body = body.push(container(list).padding([8, 16]).width(Fill).style(move |_| crate::ui::panel(roles::ink(dark, 0.04), 15.0, None)));
        let introduction = rows.iter().any(|(item, _)| *item == Item::Introduction);
        if introduction || !app.tray.new_on_open.is_empty() {
            let mut actions = row![].spacing(12);
            if introduction {
                let brand = crate::shell_art::accent().fill();
                actions = actions.push(button(container(text(tr("Open introduction")).size(14).font(medium())).center_y(44)).padding([0, 16])
                    .on_press(Message::Tray(Action::Run(Item::Introduction)))
                    .style(move |_, status| button::Style {
                        background: Some(if matches!(status, button::Status::Hovered) { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand }.into()),
                        text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }));
            }
            if !app.tray.new_on_open.is_empty() {
                actions = actions.push(button(container(text(tr("Mark all read")).size(14).font(medium())).center_y(44)).padding([0, 16])
                    .on_press(Message::Tray(Action::MarkAllRead))
                    .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.1 } else { 0.06 }).into()),
                        text_color: roles::ink(dark, 0.95), border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }));
            }
            body = body.push(container(actions).padding([0, 16]));
        }
        body = body.push(container(text(tr("Updates stay here until you clear them.")).size(12).font(mono()).color(roles::ink(dark, 0.45))).padding([0, 16]));
    }
    let panel = container(body).width(432).padding([24, 16]).style(move |_| container::Style {
        background: Some(roles::sidebar(dark).into()),
        border: Border { radius: 8.0.into(), width: 1.0, color: roles::ink(dark, 0.1) },
        shadow: Shadow { color: Color { a: if dark { 0.45 } else { 0.16 }, ..Color::BLACK }, offset: Vector::new(0.0, 8.0), blur_radius: 28.0 },
        ..Default::default()
    });
    let backdrop = mouse_area(container(Space::new().width(Fill).height(Fill)).width(Fill).height(Fill)).on_press(Message::Tray(Action::Close));
    // The panel itself swallows presses, so only the area around it closes the tray.
    let placed = container(mouse_area(panel).on_press(Message::Tray(Action::Hold)))
        .width(Fill).height(Fill).align_bottom(Fill).padding(Padding { left, bottom, ..Padding::ZERO });
    Some(stack![backdrop, placed].into())
}
