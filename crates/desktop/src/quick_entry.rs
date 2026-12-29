//! Quick Entry (app/quick-entry, electron/quick-entry.ts): the global-hotkey
//! mini window, ⌘⇧Space (Ctrl+Shift+Space elsewhere) from any app. One input
//! plus a session target, nothing else: Enter sends and hides, an empty Enter
//! does nothing, Escape or clicking away dismisses without sending.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::{Code, HotKey, Modifiers}};
use iced::{Alignment, Element, Fill, Size, Subscription, Task, widget::{Space, column, container, pick_list, row, text_input}, window};

pub(super) const INPUT: &str = "quick-entry-input";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target { NewChat, Current }
impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(match self { Self::NewChat => tr("New chat"), Self::Current => tr("Current chat") }) }
}

#[derive(Debug, Clone)]
pub(super) enum Action { Hotkey, Opened(window::Id), Text(String), Target(Target), Submit, Dismiss, Unfocused(window::Id) }

#[derive(Default)]
pub(super) struct State {
    pub window: Option<window::Id>,
    manager: Option<GlobalHotKeyManager>,
    hotkey: Option<u32>,
    pub registration_error: Option<String>,
    text: String,
    target: Option<Target>,
    /// Focus settles for a moment after the window opens over another app.
    opened_at: Option<std::time::Instant>,
    /// A capture the gateway rejected, offered again the next time the window opens.
    failed: Option<Retry>,
}

/// A rejected capture, the chat it was sent to and its submission. A retry goes back to that chat
/// on that gateway with the same submission, so a New chat capture does not create a second chat
/// and a retry after opening the chat again does not send a second message. Session ids are
/// scoped to their gateway, so the route is part of the chat's identity.
#[derive(Clone)]
pub(super) struct Retry {
    pub prompt: String,
    pub route: Option<super::remote::Route>,
    pub session: Option<String>,
    pub submission: Option<(String, serde_json::Value)>,
}

/// The hotkey arrives while another app is in front: bring Mercury forward so
/// the capture window takes keyboard focus.
pub(super) fn activate_app() {
    #[cfg(target_os = "macos")]
    if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
        #[allow(deprecated)]
        objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    }
}

impl State {
    /// Keep a rejected capture so reopening Quick Entry can retry it without retyping, in the chat
    /// it was sent to (which a New chat capture has already created).
    pub fn keep_for_retry(&mut self, retry: Retry) {
        self.failed = Some(retry);
        self.target = Some(Target::Current);
    }
    /// The capture was accepted; there is nothing left to retry.
    pub fn delivered(&mut self) { self.failed = None; }
    /// Register the global shortcut. Must run on the main thread (AppKit).
    pub fn register(&mut self) {
        let modifier = if cfg!(target_os = "macos") { Modifiers::META } else { Modifiers::CONTROL };
        let key = HotKey::new(Some(modifier | Modifiers::SHIFT), Code::Space);
        match GlobalHotKeyManager::new().map_err(|e| e.to_string()).and_then(|m| m.register(key).map(|_| m).map_err(|e| e.to_string())) {
            Ok(manager) => { self.hotkey = Some(key.id()); self.manager = Some(manager); }
            Err(e) => self.registration_error = Some(crate::tr_format!("The Quick Entry shortcut is unavailable: {e}", "快速输入快捷键不可用：{e}", "快速輸入的快速鍵不可用：{e}")),
        }
    }
    pub fn subscription(&self) -> Subscription<Message> {
        let Some(id) = self.hotkey else { return Subscription::none() };
        Subscription::run_with(id, |id| {
            let id = *id;
            iced::stream::channel(8, move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                let (tx, rx) = async_channel::unbounded();
                std::thread::spawn(move || while let Ok(event) = GlobalHotKeyEvent::receiver().recv() {
                    if event.id == id && event.state == HotKeyState::Pressed && tx.send_blocking(()).is_err() { break; }
                });
                while rx.recv().await.is_ok() { let _ = iced::futures::SinkExt::send(&mut out, Message::QuickEntry(Action::Hotkey)).await; }
            })
        })
    }
}

fn close(app: &mut Mercury) -> Task<Message> {
    app.quick_entry.text.clear();
    app.quick_entry.window.take().map_or_else(Task::none, window::close)
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    match action {
        Action::Hotkey if app.quick_entry.window.is_some() => close(app),
        Action::Hotkey => {
            activate_app();
            app.quick_entry.opened_at = Some(std::time::Instant::now());
            let (_, open) = window::open(window::Settings {
                size: Size::new(620.0, 100.0), resizable: false, decorations: false, level: window::Level::AlwaysOnTop,
                position: window::Position::SpecificWith(|w, m| iced::Point::new(((m.width - w.width) / 2.0).max(0.0), (m.height * 0.28).max(40.0))),
                exit_on_close_request: false, ..Default::default()
            });
            open.map(|id| Message::QuickEntry(Action::Opened(id)))
        }
        Action::Opened(id) => {
            app.quick_entry.window = Some(id);
            if app.quick_entry.text.is_empty() && let Some(failed) = &app.quick_entry.failed { app.quick_entry.text = failed.prompt.clone(); }
            Task::batch([window::gain_focus(id), iced::widget::operation::focus(INPUT)])
        }
        Action::Text(v) => { app.quick_entry.text = v; Task::none() }
        Action::Target(t) => { app.quick_entry.target = Some(t); Task::none() }
        Action::Dismiss => close(app),
        Action::Unfocused(id) if app.quick_entry.window == Some(id)
            && app.quick_entry.opened_at.is_none_or(|t| t.elapsed() > std::time::Duration::from_millis(600)) => close(app),
        Action::Unfocused(_) => Task::none(),
        Action::Submit => {
            let prompt = app.quick_entry.text.trim().to_owned();
            if prompt.is_empty() { return Task::none(); }
            let target = app.quick_entry.target.unwrap_or(if app.current.is_some() { Target::Current } else { Target::NewChat });
            if app.running || app.chat.submitting || app.chat.held.applying { return Task::none(); }
            // Retrying a rejected capture: send it again in its own chat, keeping its submission.
            if let Some(retry) = app.quick_entry.failed.clone().filter(|retry| retry.prompt == prompt && target == Target::Current) {
                let route = app.chat.connection().map(|connection| connection.route.clone());
                let session = app.current.as_ref().map(|current| current.id.clone());
                if (retry.session.is_some() && retry.session != session) || retry.route != route {
                    app.note(tr("Open the chat this capture was sent to, then press Enter to retry it."));
                    return Task::none();
                }
                if !app.chat.ready {
                    app.note(tr("Wait for this chat to connect, then press Enter to retry."));
                    return Task::none();
                }
                // Opening the chat again cleared its pending submission; the retry restores it.
                if let Some((id, params)) = retry.submission { app.restore_capture_submission(id, params); }
                let hide = close(app);
                app.screen = super::Screen::Chat;
                return Task::batch([hide, app.send_prompt(prompt, false)]);
            }
            if target == Target::NewChat {
                if app.chat.roster_audience.is_some() {
                    app.note(tr("Return to General or a project to create a new chat."));
                    return Task::none();
                }
                if app.draft_files.pending > 0 {
                    app.note(tr("Wait for the attachment to finish before opening another tab."));
                    return Task::none();
                }
            }
            let hide = close(app);
            app.screen = super::Screen::Chat;
            Task::batch([hide, app.quick_chat(prompt, target == Target::NewChat)])
        }
    }
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let state = &app.quick_entry;
    let target = state.target.unwrap_or(if app.current.is_some() { Target::Current } else { Target::NewChat });
    let input = text_input(tr("Ask Mercury anything…"), &state.text).id(INPUT).on_input(|v| Message::QuickEntry(Action::Text(v)))
        .on_submit(Message::QuickEntry(Action::Submit)).size(17).padding([10, 12]).width(Fill);
    let dismiss = state.window.map_or(Action::Dismiss, Action::Unfocused);
    let input = crate::wayland::dismissible_input(input, Message::QuickEntry(dismiss));
    let hint = if app.chat.held.applying {
        tr("Applying chat settings — wait before sending")
    } else if app.running || app.chat.submitting {
        tr("Mercury is replying — wait for it to finish")
    } else {
        tr("Enter to send · Esc to dismiss")
    };
    container(column![
        row![ui::icon("comment-discussion", 16, p.accent), input].spacing(10).align_y(Alignment::Center),
        row![text(hint).size(11).color(p.muted), Space::new().width(Fill),
            pick_list([Target::NewChat, Target::Current], Some(target), |t| Message::QuickEntry(Action::Target(t))).text_size(12).padding([3, 8])].align_y(Alignment::Center),
    ].spacing(8)).padding(14).width(Fill).height(Fill).style(move |_| ui::panel(p.background, 12.0, Some(p.border))).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_entry_only_receives_focus_loss_for_the_originating_window() {
        let id = window::Id::unique();
        for status in [iced::event::Status::Ignored, iced::event::Status::Captured] {
            let route = |event| crate::quick_entry_window_event(iced::Event::Window(event), status, id);
            assert!(route(window::Event::Focused).is_none());
            assert!(matches!(route(window::Event::Unfocused),
                Some(Message::QuickEntry(Action::Unfocused(source))) if source == id));
        }
    }

    #[test]
    fn a_busy_submission_preserves_the_quick_entry_window_and_draft() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let window = window::Id::unique();
            app.quick_entry.window = Some(window);
            let waiting = "Mercury is replying — wait for it to finish";
            for (running, submitting, applying, hint) in [
                (true, false, false, waiting),
                (false, true, false, waiting),
                (false, false, true, "Applying chat settings — wait before sending"),
            ] {
                app.running = running;
                app.chat.submitting = submitting;
                app.chat.held.applying = applying;
                for target in [Target::Current, Target::NewChat] {
                    app.quick_entry.target = Some(target);
                    app.quick_entry.text = "keep this draft".into();
                    assert!(crate::interaction_tests::element_texts(view(&app)).iter().any(|text| text == hint));
                    let _task = update(&mut app, Action::Submit);
                    assert_eq!(app.quick_entry.window, Some(window));
                    assert_eq!(app.quick_entry.text, "keep this draft");
                }
            }
            app.chat.held.applying = false;
            assert!(crate::interaction_tests::element_texts(view(&app)).iter().any(|text| text == "Enter to send · Esc to dismiss"));
        });
    }

    #[test]
    fn a_refused_new_chat_preserves_the_capture_instead_of_using_the_current_chat() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.running = false;
            let window = window::Id::unique();
            app.quick_entry.window = Some(window);
            app.quick_entry.target = Some(Target::NewChat);
            app.quick_entry.text = "keep this capture".into();
            app.draft_files.pending = 1;
            let _ = update(&mut app, Action::Submit);
            assert_eq!(app.quick_entry.window, Some(window));
            assert_eq!(app.quick_entry.text, "keep this capture");
            assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("attachment to finish")));

            app.draft_files.pending = 0;
            app.chat.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "fixture-group".into() });
            let _ = update(&mut app, Action::Submit);
            assert_eq!(app.quick_entry.window, Some(window));
            assert_eq!(app.quick_entry.text, "keep this capture");
            assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("Return to General")));
        });
    }

    #[test]
    fn app_shortcuts_in_quick_entry_stay_out_of_the_main_window() {
        crate::interaction_tests::isolated_ui_test(|| {
            use iced::keyboard;
            let (mut app, _boot) = Mercury::new();
            app.onboarding.open = false;
            app.screen = crate::Screen::Chat;
            let quick = window::Id::unique();
            let _ = update(&mut app, Action::Opened(quick));
            let main = app.webview.window.unwrap();
            let shortcut = |window, character: &str, modifiers: keyboard::Modifiers| {
                let key = keyboard::Key::Character(character.into());
                let event = iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(), modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
                    location: keyboard::Location::Standard, modifiers, text: None, repeat: false,
                });
                crate::window_input_event(event, iced::event::Status::Captured, window).unwrap()
            };
            for (character, modifiers) in [
                ("k", keyboard::Modifiers::COMMAND),
                (",", keyboard::Modifiers::COMMAND),
                ("m", keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT),
            ] {
                let _ = app.update(shortcut(quick, character, modifiers));
                assert!(!app.commands.is_open() && app.screen == crate::Screen::Chat && !app.models.picker,
                    "{character} shortcut escaped Quick Entry");
            }
            assert_eq!(app.quick_entry.window, Some(quick));
            let _ = app.update(shortcut(quick, "w", keyboard::Modifiers::COMMAND));
            assert_eq!(app.quick_entry.window, None);
            assert_eq!(app.webview.window, Some(main));
            let _ = app.update(shortcut(main, "k", keyboard::Modifiers::COMMAND));
            assert!(app.commands.is_open(), "the main window still opens its palette");
        });
    }
}
