//! A bot's Screen (plugins/mercury-bots screen-hero.tsx, screen-pane.tsx, display/*): the card on
//! a bot's page with a thumbnail every four seconds and Start / Open live, and the live pane that
//! shows its desktop as it changes, where you Take over and Hand back. The screen itself is
//! `mercury_engine::bot_desktop`: Xvnc + Xfce on a private socket in the bot's own folder, so this
//! module reads that socket directly instead of the renderer's observe ticket.
//!
//! Input reaches the screen only while this window holds the lease; the thumbnail is never taken
//! while a person holds it. Screens run on Linux hosts; elsewhere the card says so.
use crate::i18n::tr;
use super::{Mercury, Message, Screen, ui};
use crate::appearance::text;
use crate::portal_shell::{mono, roles};
use mercury_engine::bot_desktop::{self, Desktop, Status, lease::{self, Lease}, rfb};
use iced::{
    Alignment, Border, Color, Element, Fill, Length, Point, Size, Subscription, Task,
    widget::{Space, button, column, container, image, mouse_area, responsive, row, stack},
};
use std::{path::PathBuf, sync::{Arc, Mutex, mpsc}, time::Duration};

pub(super) const THUMBNAIL_EVERY: Duration = Duration::from_secs(4);

/// What one look at the screen found.
#[derive(Clone, Debug)]
pub(super) struct Snapshot { pub status: Status, pub lease: Lease, thumbnail: Option<image::Handle> }

/// Where the live view's input goes: the writer thread of its connection.
#[derive(Clone)]
pub(super) struct Input(pub(super) mpsc::Sender<ScreenWrite>);
impl std::fmt::Debug for Input { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Input") } }

#[derive(Debug, PartialEq)]
pub(super) enum ScreenWrite {
    #[cfg(unix)]
    Refresh([u8; 10]),
    Input { epoch: u64, bytes: Vec<u8> },
}

struct ScreenSocket(#[cfg(unix)] std::os::unix::net::UnixStream);

impl Drop for ScreenSocket {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Clone, Debug)]
pub(super) enum Event { Attached(Input), Frame(image::Handle, u32, u32), Ended(String) }

#[derive(Clone, Debug)]
pub(super) enum Control {
    TakeOver,
    HandBack { epoch: u64, force: bool },
}

#[derive(Clone, Debug)]
pub(super) enum Action {
    Tick,
    Looked(PathBuf, Result<Snapshot, String>),
    Start(String, PathBuf),
    Stop,
    Done(PathBuf, Result<Status, String>),
    OpenLive(String, PathBuf),
    CloseLive,
    Reconnect,
    Stream(u64, Event),
    Control(u64, Control),
    Leased(PathBuf, String, Result<Lease, String>),
    Pointer(u16, u16),
    Button(u8, bool),
    ReleaseButtons,
    Scroll(bool),
    Key(bool, u32),
    Hold,
}

struct Live {
    name: String,
    home: PathBuf,
    /// Raised on Reconnect, so the stream subscription starts over.
    generation: u64,
    frame: Option<(image::Handle, u32, u32)>,
    input: Option<Input>,
    lost: Option<String>,
    buttons: u8,
    at: (u16, u16),
}

pub(super) struct State {
    /// The current pane's viewer id. Reopening creates a different viewer.
    viewer: String,
    /// The bot whose screen was last looked at, and what was found.
    seen: Option<(PathBuf, Snapshot)>,
    stale: bool,
    busy: bool,
    error: Option<String>,
    live: Option<Live>,
    next_generation: u64,
}

impl Default for State {
    fn default() -> Self { Self { viewer: uuid::Uuid::new_v4().to_string(), seen: None, stale: false, busy: false, error: None, live: None, next_generation: 0 } }
}

impl State {
    fn snapshot(&self, home: &std::path::Path) -> Option<&Snapshot> { self.seen.as_ref().filter(|(at, _)| at == home).map(|(_, s)| s) }
    fn holding(&self, home: &std::path::Path) -> bool { self.snapshot(home).is_some_and(|s| s.lease.held_by(&self.viewer)) }
    #[cfg(test)]
    pub(super) fn viewer(&self) -> &str { &self.viewer }
    #[cfg(test)]
    pub(super) fn seen(&mut self, home: PathBuf, status: Status, lease: Lease) { self.seen = Some((home, Snapshot { status, lease, thumbnail: None })); }
    pub(super) fn live_open(&self) -> bool { self.live.is_some() }
}

/// The bot whose screen is on view: the live one, the bot page open in Agents, or the bot whose
/// chat is open in the roster.
pub(super) fn target(app: &Mercury) -> Option<(String, PathBuf)> {
    if let Some(live) = &app.bot_screen.live { return Some((live.name.clone(), live.home.clone())); }
    if app.screen == Screen::Profiles && let Some(bot) = app.profiles.selected_bot() { return Some((bot.name.clone(), bot.path.clone())); }
    if app.bots.roster && let Some(bot) = app.bots.active(app) { return Some((bot.name.clone(), app.library.as_ref()?.bot_profile(&bot.name).ok()?)); }
    None
}

fn look(name: String, home: PathBuf, thumbnail: bool) -> Result<Snapshot, String> {
    let desktop = Desktop::new(&home, name);
    let status = desktop.status();
    let thumbnail = if thumbnail && status.running { grab(&desktop)? } else { None };
    let lease = lease::get(&home);
    let thumbnail = if lease.human() { None } else { thumbnail };
    Ok(Snapshot { status, lease, thumbnail })
}

#[cfg(unix)]
fn grab(desktop: &Desktop) -> Result<Option<image::Handle>, String> {
    let Some(jpeg) = desktop.thumbnail().map_err(|e| format!("{e:#}"))? else { return Ok(None) };
    let picture = ::image::load_from_memory(&jpeg).map_err(|e| e.to_string())?.to_rgba8();
    Ok(Some(image::Handle::from_rgba(picture.width(), picture.height(), picture.into_raw())))
}
#[cfg(not(unix))]
fn grab(_: &Desktop) -> Result<Option<image::Handle>, String> { Ok(None) }

fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> impl std::future::Future<Output = Result<T, String>> {
    async move { tokio::task::spawn_blocking(work).await.map_err(|e| e.to_string())? }
}

pub(super) fn subscription(app: &Mercury) -> Subscription<Message> {
    let tick = if target(app).is_some() && bot_desktop::supported_host() {
        iced::time::every(THUMBNAIL_EVERY).map(|_| Message::BotScreen(Action::Tick))
    } else { Subscription::none() };
    let Some(live) = &app.bot_screen.live else { return tick };
    let running = app.bot_screen.snapshot(&live.home).is_some_and(|s| s.status.running);
    let stream = if running && live.lost.is_none() {
        Subscription::run_with(
            (live.home.clone(), app.bot_screen.viewer.clone(), live.generation),
            |(home, viewer, generation)| stream(home.clone(), viewer.clone(), *generation),
        )
    } else { Subscription::none() };
    let keys = if app.bot_screen.holding(&live.home) { iced::event::listen_with(key_event) } else { Subscription::none() };
    Subscription::batch([tick, stream, keys])
}

/// Opens the screen's socket and turns what it draws into frames: one thread reads the screen,
/// another writes this window's input and update requests; only the newest frame is kept, so a
/// slow window never falls behind the screen.
fn stream(home: PathBuf, viewer: String, generation: u64) -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(4, move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
        use iced::futures::SinkExt;
        let send = |event| Message::BotScreen(Action::Stream(generation, event));
        let latest: Arc<Mutex<Option<rfb::Frame>>> = Arc::default();
        let (notify, drawn) = async_channel::bounded::<Result<(), String>>(1);
        let (input, writes) = mpsc::channel();
        let (socket, opened) = tokio::sync::oneshot::channel();
        let slot = latest.clone();
        let requests = input.clone();
        std::thread::spawn(move || {
            let ended = read_screen(&home, viewer, &slot, &notify, &requests, writes, socket);
            let _ = notify.send_blocking(Err(ended));
        });
        let _socket = opened.await.ok();
        let _ = out.send(send(Event::Attached(Input(input)))).await;
        while let Ok(next) = drawn.recv().await {
            if let Err(reason) = next { let _ = out.send(send(Event::Ended(reason))).await; return; }
            let Some(frame) = latest.lock().ok().and_then(|mut slot| slot.take()) else { continue };
            let handle = image::Handle::from_rgba(frame.width, frame.height, frame.rgba);
            if out.send(send(Event::Frame(handle, frame.width, frame.height))).await.is_err() { return; }
        }
    })
}

#[cfg(unix)]
fn read_screen(home: &std::path::Path, viewer: String, slot: &Mutex<Option<rfb::Frame>>, notify: &async_channel::Sender<Result<(), String>>,
    requests: &mpsc::Sender<ScreenWrite>, writes: mpsc::Receiver<ScreenWrite>, socket: tokio::sync::oneshot::Sender<ScreenSocket>) -> String {
    use std::io::Write;
    let run = || -> anyhow::Result<()> {
        let mut stream = Desktop::new(home, "").connect()?;
        if socket.send(ScreenSocket(stream.try_clone()?)).is_err() { return Ok(()); }
        let mut frame = rfb::handshake(&mut stream)?;
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut writer = stream.try_clone()?;
        let input_home = home.to_owned();
        std::thread::spawn(move || {
            while let Ok(message) = writes.recv() {
                let result = match message {
                    ScreenWrite::Refresh(bytes) => writer.write_all(&bytes).map_err(Into::into),
                    ScreenWrite::Input { epoch, bytes } => lease::while_held(&input_home, &viewer, epoch, || {
                        writer.write_all(&bytes)?;
                        Ok(())
                    }),
                };
                if result.is_err() {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    break;
                }
            }
        });
        let _ = requests.send(ScreenWrite::Refresh(rfb::request(&frame, false)));
        loop {
            match rfb::read(&mut stream, &mut frame)? {
                rfb::Update::Other => continue,
                rfb::Update::Resized => { let _ = requests.send(ScreenWrite::Refresh(rfb::request(&frame, false))); }
                rfb::Update::Drawn => {
                    if let Ok(mut latest) = slot.lock() { *latest = Some(frame.clone()); }
                    let _ = notify.try_send(Ok(()));
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = requests.send(ScreenWrite::Refresh(rfb::request(&frame, true)));
                }
            }
        }
    };
    match run() { Ok(()) => tr("the screen closed").into(), Err(error) => format!("{error:#}") }
}
#[cfg(not(unix))]
fn read_screen(_: &std::path::Path, _: String, _: &Mutex<Option<rfb::Frame>>, _: &async_channel::Sender<Result<(), String>>,
    _: &mpsc::Sender<ScreenWrite>, _: mpsc::Receiver<ScreenWrite>, _: tokio::sync::oneshot::Sender<ScreenSocket>) -> String {
    tr("Bot screens run on Linux hosts").into()
}

fn key_event(event: iced::Event, _: iced::event::Status, _: iced::window::Id) -> Option<Message> {
    let (down, key) = match event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { key, .. }) => (true, key),
        iced::Event::Keyboard(iced::keyboard::Event::KeyReleased { key, .. }) => (false, key),
        _ => return None,
    };
    keysym(&key).map(|sym| Message::BotScreen(Action::Key(down, sym)))
}

/// The X keysym for a key (X11 keysymdef.h): named keys by table, characters by their code point.
pub(super) fn keysym(key: &iced::keyboard::Key) -> Option<u32> {
    use iced::keyboard::{Key, key::Named};
    const NAMED: &[(Named, u32)] = &[
        (Named::Enter, 0xff0d), (Named::Backspace, 0xff08), (Named::Tab, 0xff09), (Named::Escape, 0xff1b), (Named::Delete, 0xffff),
        (Named::Insert, 0xff63), (Named::Home, 0xff50), (Named::End, 0xff57), (Named::PageUp, 0xff55), (Named::PageDown, 0xff56),
        (Named::ArrowLeft, 0xff51), (Named::ArrowUp, 0xff52), (Named::ArrowRight, 0xff53), (Named::ArrowDown, 0xff54),
        (Named::Shift, 0xffe1), (Named::Control, 0xffe3), (Named::Alt, 0xffe9), (Named::Super, 0xffeb), (Named::Meta, 0xffeb), (Named::Space, 0x20),
        (Named::F1, 0xffbe), (Named::F2, 0xffbf), (Named::F3, 0xffc0), (Named::F4, 0xffc1), (Named::F5, 0xffc2), (Named::F6, 0xffc3),
        (Named::F7, 0xffc4), (Named::F8, 0xffc5), (Named::F9, 0xffc6), (Named::F10, 0xffc7), (Named::F11, 0xffc8), (Named::F12, 0xffc9),
    ];
    match key {
        Key::Named(named) => NAMED.iter().find(|(n, _)| n == named).map(|(_, sym)| *sym),
        Key::Character(text) => {
            let mut chars = text.chars();
            let c = chars.next()?;
            if chars.next().is_some() { return None; }
            let point = u32::from(c);
            Some(if (0x20..=0x7e).contains(&point) || (0xa0..=0xff).contains(&point) { point } else { 0x0100_0000 + point })
        }
        Key::Unidentified => None,
    }
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let state = &mut app.bot_screen;
    let act = |action| Message::BotScreen(action);
    match action {
        Action::Tick => {
            let Some((name, home)) = target(app) else { return Task::none() };
            // The live view shows the screen itself; it needs only the status and the lease.
            let thumbnail = app.bot_screen.live.is_none();
            let at = home.clone();
            return Task::perform(blocking(move || look(name, home, thumbnail)), move |found| act(Action::Looked(at.clone(), found)));
        }
        Action::Looked(home, found) => {
            if target(app).is_none_or(|(_, current)| home != current) { return Task::none(); }
            let state = &mut app.bot_screen;
            match found {
                Ok(mut snapshot) => {
                    if let Some(previous) = state.snapshot(&home) {
                        let unreadable_lease = snapshot.lease.human() && snapshot.lease.viewer_id.is_none();
                        if snapshot.lease.epoch < previous.lease.epoch && !unreadable_lease {
                            return Task::none();
                        }
                        if snapshot.thumbnail.is_none() && snapshot.status.running && !snapshot.lease.human()
                            && snapshot.lease.epoch == previous.lease.epoch
                        {
                            snapshot.thumbnail = previous.thumbnail.clone();
                        }
                    }
                    state.stale = false;
                    state.seen = Some((home, snapshot));
                }
                Err(_) => state.stale = state.snapshot(&home).is_some(),
            }
        }
        Action::Start(name, home) => {
            state.busy = true; state.error = None;
            let at = home.clone();
            return Task::perform(blocking(move || Desktop::new(&home, name).start(Duration::from_secs(30)).map_err(|e| format!("{e:#}"))), move |r| act(Action::Done(at.clone(), r)));
        }
        Action::Stop => {
            let Some((name, home)) = target(app) else { return Task::none() };
            let state = &mut app.bot_screen;
            state.busy = true; state.error = None;
            let at = home.clone();
            return Task::perform(blocking(move || Desktop::new(&home, name).stop().map_err(|e| format!("{e:#}"))), move |r| act(Action::Done(at.clone(), r)));
        }
        Action::Done(home, result) => {
            state.busy = false;
            match result {
                Ok(status) => {
                    let lease = lease::get(&home);
                    if let Some(live) = &mut state.live && live.home == home {
                        live.lost = None;
                        live.frame = None;
                        live.input = None;
                        live.generation = state.next_generation;
                        state.next_generation = state.next_generation.wrapping_add(1);
                    }
                    state.seen = Some((home, Snapshot { status, lease, thumbnail: None }));
                    return update(app, Action::Tick);
                }
                Err(error) => state.error = Some(error),
            }
        }
        Action::OpenLive(name, home) => {
            let close_previous = update(app, Action::CloseLive);
            let state = &mut app.bot_screen;
            state.viewer = uuid::Uuid::new_v4().to_string();
            state.error = None;
            state.live = Some(Live { name, home, generation: state.next_generation, frame: None, input: None, lost: None, buttons: 0, at: (0, 0) });
            state.next_generation = state.next_generation.wrapping_add(1);
            return Task::batch([close_previous, release_focus(), update(app, Action::Tick)]);
        }
        Action::CloseLive => {
            let Some(live) = state.live.take() else { return Task::none() };
            let viewer = state.viewer.clone();
            return Task::future(blocking(move || {
                let lease = lease::get(&live.home);
                if lease.held_by(&viewer) {
                    lease::release_after_close(&live.home, &viewer, lease.epoch).map_err(|e| format!("{e:#}"))?;
                }
                Ok(())
            })).discard();
        }
        Action::Reconnect => if let Some(live) = &mut state.live {
            live.lost = None;
            live.frame = None;
            live.input = None;
            live.generation = state.next_generation;
            state.next_generation = state.next_generation.wrapping_add(1);
        },
        Action::Stream(generation, event) => {
            let Some(live) = state.live.as_mut().filter(|live| live.generation == generation) else { return Task::none() };
            match event {
                Event::Attached(input) => live.input = Some(input),
                Event::Frame(handle, width, height) => live.frame = Some((handle, width, height)),
                Event::Ended(reason) => { live.input = None; live.lost = Some(reason); }
            }
        }
        Action::Control(generation, change) => {
            let Some(live) = state.live.as_ref().filter(|live| live.generation == generation) else { return Task::none() };
            let (viewer, home) = (state.viewer.clone(), live.home.clone());
            let (for_viewer, at) = (viewer.clone(), home.clone());
            return Task::perform(blocking(move || match change {
                Control::TakeOver => lease::acquire(&home, &viewer, "take over"),
                Control::HandBack { epoch, force } => lease::release_observed(&home, &viewer, epoch, force),
            }.map_err(|e| format!("{e:#}"))), move |r| act(Action::Leased(at.clone(), for_viewer.clone(), r)));
        }
        Action::Leased(home, viewer, result) => {
            if state.viewer != viewer || state.live.as_ref().is_none_or(|live| live.home != home) {
                if let Ok(lease) = result && lease.held_by(&viewer) {
                    return Task::future(blocking(move || {
                        lease::release_after_close(&home, &viewer, lease.epoch).map_err(|e| format!("{e:#}"))
                    })).discard();
                }
                return Task::none();
            }
            match result {
                Ok(lease) => {
                    let taken = lease.held_by(&viewer);
                    if let Some((at, snapshot)) = &mut state.seen && *at == home {
                        if lease.epoch < snapshot.lease.epoch { return Task::none(); }
                        if lease.human() { snapshot.thumbnail = None; }
                        snapshot.lease = lease;
                    }
                    state.error = None;
                    if taken { return release_focus(); }
                }
                Err(error) => state.error = Some(error),
            }
        }
        Action::Pointer(x, y) => if let Some(live) = &mut state.live {
            live.at = (x, y);
            let buttons = live.buttons;
            return send(state, rfb::pointer(buttons, x, y).to_vec());
        },
        Action::Button(bit, down) => if let Some(live) = &mut state.live {
            if down { live.buttons |= bit } else { live.buttons &= !bit }
            let (buttons, (x, y)) = (live.buttons, live.at);
            return send(state, rfb::pointer(buttons, x, y).to_vec());
        },
        Action::ReleaseButtons => if let Some(live) = &mut state.live && live.buttons != 0 {
            live.buttons = 0;
            let (x, y) = live.at;
            return send(state, rfb::pointer(0, x, y).to_vec());
        },
        Action::Scroll(up) => if let Some(live) = &state.live {
            let (x, y) = live.at;
            let bit = if up { 8 } else { 16 };
            let mut bytes = rfb::pointer(live.buttons | bit, x, y).to_vec();
            bytes.extend(rfb::pointer(live.buttons, x, y));
            return send(state, bytes);
        },
        Action::Key(down, sym) => return send(state, rfb::key(down, sym).to_vec()),
        Action::Hold => {}
    }
    Task::none()
}

/// The chat composer behind the pane lets go of the keyboard, so keys meant for the screen are
/// not typed into it as well.
fn release_focus() -> Task<Message> {
    iced::advanced::widget::operate(iced::advanced::widget::operation::focusable::unfocus())
}

/// Input reaches the screen only from the viewer that holds the lease.
fn send(state: &State, bytes: Vec<u8>) -> Task<Message> {
    if let Some(live) = &state.live
        && let Some(snapshot) = state.snapshot(&live.home)
        && snapshot.lease.held_by(&state.viewer)
        && let Some(Input(input)) = &live.input
    {
        let _ = input.send(ScreenWrite::Input { epoch: snapshot.lease.epoch, bytes });
    }
    Task::none()
}

/// Screens run on Linux hosts: what the last look said, or this host before any look.
fn unsupported(snapshot: Option<&Snapshot>) -> bool { snapshot.map_or(!bot_desktop::supported_host(), |s| !s.status.supported) }

/// The one-line state of the screen (portalWatching / portalYouControl / …).
fn line(state: &State, status: Option<&Snapshot>) -> &'static str {
    if unsupported(status) { return tr("Not available on this host"); }
    let Some(snapshot) = status else { return tr("Checking the screen…") };
    if !snapshot.status.installed { return tr("Not installed on host"); }
    if !snapshot.status.running { return tr("Stopped"); }
    if snapshot.lease.held_by(&state.viewer) { tr("Live · you are in control") }
    else if snapshot.lease.human() { tr("Live · another viewer in control") }
    else { tr("Live · agent in control") }
}

fn action_button<'a>(label: &'a str, message: Option<Message>, dark: bool, primary: bool) -> Element<'a, Message> {
    let brand = crate::shell_art::accent().fill();
    button(text(label).size(13).font(ui::medium())).padding([7, 14]).on_press_maybe(message)
        .style(move |_, status| {
            let hover = matches!(status, button::Status::Hovered);
            let fill = if primary { if hover { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand } } else { roles::ink(dark, if hover { 0.1 } else { 0.06 }) };
            button::Style { background: Some(fill.into()), text_color: if primary { Color::WHITE } else { roles::ink(dark, 0.95) },
                border: Border { radius: 4.0.into(), ..Default::default() }, ..Default::default() }
        }).into()
}

/// The Screen card on a bot's page (screen-hero.tsx).
pub(super) fn hero<'a>(app: &'a Mercury, name: &str, home: &std::path::Path) -> Element<'a, Message> {
    let dark = app.dark; let state = &app.bot_screen;
    let snapshot = state.snapshot(home);
    let live = snapshot.is_some_and(|s| s.status.running);
    let dot = if live { roles::online(dark) } else { roles::ink(dark, 0.35) };
    let head = row![
        text(tr("Screen")).size(15).font(ui::medium()),
        container(Space::new().width(6).height(6)).style(move |_| ui::panel(dot, 3.0, None)),
        text(line(state, snapshot)).size(12).font(mono()).color(roles::ink(dark, 0.6)),
        Space::new().width(Fill),
    ].spacing(8).align_y(Alignment::Center);
    let placeholder = |words: &'static str| -> Element<'a, Message> { container(text(words).size(13).color(roles::ink(dark, 0.55))).center(Fill).into() };
    let picture: Element<'a, Message> = match snapshot {
        _ if unsupported(snapshot) => placeholder(tr("Bot screens run on Linux gateway hosts")),
        None => placeholder(tr("Checking the screen…")),
        Some(s) if !s.status.running => placeholder(tr("Screen is off")),
        Some(s) if s.lease.human() => placeholder(tr("Hidden while someone has control")),
        Some(s) => match &s.thumbnail {
            Some(handle) => image(handle.clone()).content_fit(iced::ContentFit::Contain).width(Fill).height(Fill).into(),
            None if state.stale => placeholder(tr("Last seen — screen unreachable")),
            None => placeholder(tr("Checking the screen…")),
        },
    };
    let picture = container(picture).width(Fill).height(Length::Fixed(200.0)).clip(true)
        .style(move |_| ui::panel(roles::ink(dark, 0.05), 8.0, Some(roles::ink(dark, 0.08))));
    let (name, home) = (name.to_owned(), home.to_path_buf());
    let open = Message::BotScreen(Action::OpenLive(name.clone(), home.clone()));
    let control: Element<'a, Message> = match snapshot {
        Some(s) if s.status.running => action_button(tr("Open live"), Some(open), dark, true),
        Some(s) if s.status.supported && s.status.installed => action_button(tr("Start"), (!state.busy).then(|| Message::BotScreen(Action::Start(name, home))), dark, true),
        Some(s) if s.status.supported => action_button(tr("Install"), Some(open), dark, false),
        _ => Space::new().into(),
    };
    let mut body = column![head, picture, row![Space::new().width(Fill), control]].spacing(12);
    if let Some(error) = &state.error { body = body.push(text(error.clone()).size(12).color(roles::danger(dark))); }
    container(body).padding(16).width(Fill).style(move |_| ui::panel(roles::ink(dark, 0.03), 9.0, Some(roles::ink(dark, 0.07)))).into()
}

/// The live Screen pane over the window (screen-pane.tsx).
pub(super) fn pane(app: &Mercury) -> Option<Element<'_, Message>> {
    let state = &app.bot_screen;
    let live = state.live.as_ref()?;
    let dark = app.dark;
    let act = Message::BotScreen;
    let snapshot = state.snapshot(&live.home);
    let holding = state.holding(&live.home);
    let other = snapshot.is_some_and(|s| s.lease.human() && !holding);
    let who = if holding { tr("You are in control") } else if other { tr("Another viewer is in control") } else { tr("Agent is in control") };
    let mut head = row![
        text(crate::tr_format!("{} · Screen", "{} · 屏幕", "{} · 螢幕", live.name)).size(18).font(ui::medium()),
        text(line(state, snapshot)).size(12).font(mono()).color(roles::ink(dark, 0.6)),
        Space::new().width(Fill),
    ].spacing(12).align_y(Alignment::Center);
    if let Some(shown) = snapshot.filter(|s| s.status.running) {
        // Bind the button to the pane and lease the operator actually saw.
        let control = |change| Some(act(Action::Control(live.generation, change)));
        let hand_back = |force| control(Control::HandBack { epoch: shown.lease.epoch, force });
        head = head.push(text(who).size(12).color(if holding { roles::danger(dark) } else { roles::ink(dark, 0.6) }));
        head = head.push(if holding { action_button(tr("Hand back"), hand_back(false), dark, true) }
            else if other { action_button(tr("Hand back (force)"), hand_back(true), dark, false) }
            else { action_button(tr("Take over"), control(Control::TakeOver), dark, true) });
        head = head.push(action_button(tr("Stop"), (!state.busy).then_some(act(Action::Stop)), dark, false));
    }
    head = head.push(action_button(tr("Close"), Some(act(Action::CloseLive)), dark, false));
    let note = |title: &'static str, body: String, extra: Option<Element<'static, Message>>| -> Element<'static, Message> {
        let mut col = column![text(title).size(20).font(crate::appearance::DISPLAY_FONT), text(body).size(14).color(roles::ink(dark, 0.7))].spacing(10).max_width(520).align_x(Alignment::Center);
        if let Some(extra) = extra { col = col.push(extra); }
        container(col).center(Fill).into()
    };
    let body: Element<'_, Message> = match snapshot {
        _ if unsupported(snapshot) => note(tr("No bot screen on this host"), tr("Bot screens run on Linux gateway hosts. This bot uses the host’s own display.").into(), None),
        None => note(tr("Connecting to the screen…"), String::new(), None),
        Some(s) if !s.status.installed => {
            let command = s.status.install_command.clone().unwrap_or_else(|| tr("Install TigerVNC (Xvnc) and the Xfce core with this distro's tools.").into());
            note(tr("Screen packages missing"), tr("The gateway host needs TigerVNC and the Xfce core to give this bot a screen. Run on the host:").into(),
                Some(container(iced::widget::text(command).size(12).font(mono())).padding(10).style(move |_| ui::panel(roles::ink(dark, 0.06), 6.0, None)).into()))
        }
        Some(s) if !s.status.running => note(tr("Screen is off"), tr("Start this agent’s desktop to watch what it does and take over when it needs you.").into(),
            Some(action_button(tr("Start screen"), (!state.busy).then(|| act(Action::Start(live.name.clone(), live.home.clone()))), dark, true))),
        Some(_) => match (&live.lost, &live.frame) {
            (Some(reason), _) => note(tr("Screen stream ended"), reason.clone(), Some(action_button(tr("Reconnect"), Some(act(Action::Reconnect)), dark, true))),
            (None, None) => note(tr("Connecting to the screen…"), String::new(), None),
            (None, Some((handle, width, height))) => screen(handle.clone(), *width, *height, holding, dark),
        },
    };
    let mut panel = column![head, body].spacing(14);
    if let Some(error) = &state.error { panel = panel.push(text(error.clone()).size(12).color(roles::danger(dark))); }
    let panel = container(panel).padding(18).width(Fill).height(Fill)
        .style(move |_| container::Style { background: Some(roles::sidebar(dark).into()), border: Border { radius: 10.0.into(), width: 1.0, color: roles::ink(dark, 0.1) }, ..Default::default() });
    let scrim = container(Space::new().width(Fill).height(Fill)).width(Fill).height(Fill)
        .style(|_| container::Style { background: Some(Color { a: 0.5, ..Color::BLACK }.into()), ..Default::default() });
    Some(stack![scrim, container(mouse_area(panel).on_press(act(Action::Hold))).padding(28).width(Fill).height(Fill)].into())
}

/// The screen, fitted to the pane; while you hold control it takes the pointer, with a red edge.
fn screen<'a>(handle: image::Handle, width: u32, height: u32, holding: bool, dark: bool) -> Element<'a, Message> {
    responsive(move |size: Size| {
        let scale = (size.width / width as f32).min(size.height / height as f32).max(0.01);
        let shown = Size::new(width as f32 * scale, height as f32 * scale);
        let picture = image(handle.clone()).width(shown.width).height(shown.height);
        let edge = if holding { roles::danger(dark) } else { roles::ink(dark, 0.12) };
        let mut area = mouse_area(container(picture).style(move |_| container::Style { border: Border { width: if holding { 2.0 } else { 1.0 }, color: edge, radius: 2.0.into() }, ..Default::default() }));
        if holding {
            let at = move |p: Point| {
                let x = (p.x / scale).clamp(0.0, width.saturating_sub(1) as f32) as u16;
                let y = (p.y / scale).clamp(0.0, height.saturating_sub(1) as f32) as u16;
                Message::BotScreen(Action::Pointer(x, y))
            };
            area = area.on_move(at)
                // MouseArea only reports releases inside its bounds. End a drag at the edge,
                // before a release in the surrounding pane can leave a button held down.
                .on_exit(Message::BotScreen(Action::ReleaseButtons))
                .on_press(Message::BotScreen(Action::Button(1, true))).on_release(Message::BotScreen(Action::Button(1, false)))
                .on_middle_press(Message::BotScreen(Action::Button(2, true))).on_middle_release(Message::BotScreen(Action::Button(2, false)))
                .on_right_press(Message::BotScreen(Action::Button(4, true))).on_right_release(Message::BotScreen(Action::Button(4, false)))
                .on_scroll(|delta| {
                    let dy = match delta { iced::mouse::ScrollDelta::Lines { y, .. } | iced::mouse::ScrollDelta::Pixels { y, .. } => y };
                    Message::BotScreen(Action::Scroll(dy > 0.0))
                });
        }
        container(area).center(Fill).into()
    }).into()
}

#[cfg(test)]
mod tests;
