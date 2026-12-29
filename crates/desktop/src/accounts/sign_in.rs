//! In-app sign-in for a CLI-backed provider: one attempt at a time, tied to the profile and the
//! account it was started for, judged by the CLI's exit status and the login it left behind.
use super::{Action, Mercury, Message, State, settings, ui};
use crate::appearance::text;
use crate::i18n::tr;
use mercury_engine::{CancellationToken, accounts::{self, Outcome, Start, Step}};
use iced::{Alignment, Color, Element, Fill, Task, futures::{Stream, stream}, widget::{button, column, row, text_input}};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct Code(pub(super) String);

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase { Starting, Running, Failed }

#[derive(Debug, Clone)]
pub(crate) enum Progress {
    Started,
    Event(accounts::Event),
    Notice(String),
    Failed(Start),
    Done(Outcome),
}

/// One CLI sign-in, from the click that named its account to the moment it ends. It is the only
/// place the account and the running CLI live, so ending it is one call.
pub(super) struct Attempt {
    pub(super) profile: PathBuf,
    pub(super) provider: &'static str,
    /// The owner token: every attempt takes the next number, so a reply from an older one is dropped.
    generation: u64,
    phase: Phase,
    pub(super) url: Option<String>,
    pub(super) code: String,
    error: Option<String>,
    notice: Option<String>,
    cancel: CancellationToken,
    codes: async_channel::Sender<String>,
}

impl Attempt {
    /// Whether a reply with this generation still belongs to the attempt on screen. A reply for an
    /// attempt that another click replaced, or for a profile this window no longer shows, must
    /// never be applied: it would name one account and change another.
    fn owns(&self, profile: &Path, generation: u64) -> bool { self.generation == generation && self.profile == profile }
}
pub(super) fn local(app: &Mercury) -> Option<&Path> {
    if app.connections.config.mode != crate::connections::Mode::Local || app.chat.is_remote() {
        return None;
    }
    app.library.as_ref().map(|library| library.root())
}

pub(super) fn status(app: &Mercury, provider: &accounts::Provider) -> accounts::Status {
    if provider.login.is_none() { return accounts::status(provider.id); }
    if app.accounts.cli_account.as_ref().is_some_and(|(root, id)| *id == provider.id && local(app) == Some(root)) {
        return accounts::Status { logged_in: true, source: tr("CLI sign-in").to_owned() };
    }
    accounts::Status::default()
}

// Only Claude Code currently declares a CLI login. Never use the global account file for this card.
pub(crate) fn refresh(app: &mut Mercury, logout: Option<&'static str>) -> Task<Message> {
    let Some(profile) = local(app).map(Path::to_owned) else { return Task::none() };
    let Some(provider) = accounts::CATALOG.iter().find(|p| p.login.is_some()) else { return Task::none() };
    if app.accounts.attempt.is_some() || app.accounts.signing_out { return Task::none(); }
    if let Some(id) = logout {
        if id != provider.id || !status(app, provider).logged_in { return Task::none(); }
        app.accounts.signing_out = true;
        app.accounts.run += 1;
    }
    let run = app.accounts.run;
    Task::perform(async move {
        let result = if logout.is_some() { Some(accounts::cli_disconnect(&profile, provider).await) } else { None };
        let connected = accounts::cli_connected(&profile, provider).await;
        Action::Checked(run, profile, provider.id, connected, result)
    }, Message::Account)
}

pub(super) fn checked(app: &mut Mercury, run: u64, profile: PathBuf, id: &'static str, connected: bool, logout: Option<bool>) {
    if app.accounts.run != run || local(app) != Some(&profile) { return; }
    let state = &mut app.accounts;
    state.signing_out = false;
    state.cli_account = connected.then_some((profile, id));
    if let Some(ok) = logout {
        if !ok || connected {
            state.error = Some(tr("Could not confirm sign-out. Try again.").into());
        } else {
            state.notice = Some(crate::tr_format!("{} was removed.", "已移除 {}。", "已移除 {}。", name(id)));
        }
    }
}

pub(crate) fn retain_local(app: &mut Mercury) {
    if let Some(attempt) = &app.accounts.attempt && local(app) != Some(&attempt.profile) {
        stop(&mut app.accounts.attempt);
    }
    if let Some((profile, _)) = &app.accounts.cli_account && local(app) != Some(profile) {
        app.accounts.cli_account = None;
        app.accounts.signing_out = false;
    }
}

/// Start (or restart) the sign-in of `id`, replacing whatever attempt was on screen.
pub(super) fn begin(app: &mut Mercury, id: &'static str) -> Task<Message> {
    if app.accounts.login.is_some() || app.accounts.starting.is_some() { return Task::none(); }
    app.sync_terminal_context();
    if !app.terminal.local() { return Task::none(); }
    let Some(profile) = local(app).map(Path::to_owned) else { return Task::none() };
    let (generation, cancel, codes) = replace(&mut app.accounts, profile.clone(), id);
    Task::run(drive(profile, id, cancel, codes), move |progress| Message::Account(Action::Progress(generation, progress)))
}

/// Replace whatever attempt there was, stopping its CLI, and return the new attempt's generation,
/// the token that stops it, and the channel its pasted codes arrive on.
fn replace(state: &mut State, profile: PathBuf, id: &'static str) -> (u64, CancellationToken, async_channel::Receiver<String>) {
    stop(&mut state.attempt);
    state.run += 1;
    let generation = state.run;
    state.error = None;
    state.notice = None;
    let cancel = CancellationToken::new();
    let (codes, code_input) = async_channel::bounded(1);
    state.attempt = Some(Attempt {
        profile, provider: id, generation, phase: Phase::Starting,
        url: None, code: String::new(), error: None, notice: None, cancel: cancel.clone(), codes,
    });
    (generation, cancel, code_input)
}

/// End the attempt on screen, if any, and stop the CLI it started.
pub(super) fn stop(attempt: &mut Option<Attempt>) {
    if let Some(attempt) = attempt.take() { attempt.cancel.cancel(); }
}

pub(crate) fn gateway_down(app: &mut Mercury) {
    stop(&mut app.accounts.attempt);
}

pub(super) fn current(state: &mut State, run: u64) -> Option<&mut Attempt> {
    state.attempt.as_mut().filter(|attempt| attempt.generation == run)
}

/// Apply one progress report from the running CLI. Reports that belong to another profile or to a
/// replaced attempt are dropped silently.
pub(super) fn progress(app: &mut Mercury, generation: u64, progress: Progress) -> Task<Message> {
    let Some(profile) = local(app).map(Path::to_owned) else { return Task::none() };
    let state = &mut app.accounts;
    if !state.attempt.as_ref().is_some_and(|attempt| attempt.owns(&profile, generation)) { return Task::none(); }
    if let Progress::Done(outcome) = progress {
        let attempt = state.attempt.as_mut().expect("owned above");
        attempt.phase = Phase::Failed;
        attempt.url = None;
        attempt.code.clear();
        attempt.notice = None;
        match outcome {
            Outcome::SignedIn(status) => {
                state.cli_account = Some((profile, attempt.provider));
                state.notice = Some(connected(attempt.provider, &status));
                stop(&mut state.attempt);
            }
            Outcome::Cancelled => stop(&mut state.attempt),
            Outcome::Failed { code, message } => attempt.error = Some(message.unwrap_or_else(|| stopped(attempt.provider, code))),
            Outcome::Unconfirmed => attempt.error = Some(crate::tr_format!(
                "The {} CLI finished but no account was saved. Try again.",
                "{} CLI 已结束，但没有保存任何账户。请重试。",
                "{} CLI 已結束，但沒有儲存任何帳戶。請重試。", name(attempt.provider))),
        }
        return Task::none();
    }
    let attempt = state.attempt.as_mut().expect("owned above");
    match progress {
        Progress::Started => attempt.phase = Phase::Running,
        Progress::Notice(notice) => attempt.notice = Some(notice),
        Progress::Failed(start) => {
            attempt.phase = Phase::Failed;
            attempt.error = Some(match start {
                Start::Missing => crate::tr_format!(
                    "The {} CLI is not installed. Install it, then sign in again.",
                    "未安装 {} CLI。请先安装，然后重新登录。",
                    "未安裝 {} CLI。請先安裝，然後重新登入。", name(attempt.provider)),
                Start::Unsupported => tr("This provider signs in from its own terminal.").into(),
                Start::Failed(reason) => reason,
            });
        }
        Progress::Event(event) => attempt.url = Some(event.url),
        Progress::Done(..) => unreachable!("handled above"),
    }
    Task::none()
}
/// Send the pasted code to the waiting CLI.
pub(super) fn submit(state: &mut State, run: u64) {
    if let Some(attempt) = current(state, run)
        && !attempt.code.trim().is_empty()
        && attempt.codes.try_send(attempt.code.trim().to_owned()).is_ok()
    {
        attempt.code.clear();
    }
}

fn name(id: &str) -> &'static str { accounts::provider(id).map_or("", |provider| tr(provider.name)) }

fn connected(id: &str, status: &accounts::Status) -> String {
    match status.source.is_empty() {
        true => crate::tr_format!("{} connected.", "已连接 {}。", "已連線 {}。", name(id)),
        false => crate::tr_format!("{} connected · {}.", "已连接 {} · {}。", "已連線 {} · {}。", name(id), tr(&status.source)),
    }
}

fn stopped(id: &str, code: Option<i32>) -> String {
    match code {
        Some(code) => crate::tr_format!("The {} CLI stopped (exit {}).", "{} CLI 已停止（退出码 {}）。", "{} CLI 已停止（結束碼 {}）。", name(id), code),
        None => crate::tr_format!("The {} CLI was stopped.", "{} CLI 已被停止。", "{} CLI 已被停止。", name(id)),
    }
}
/// The CLI's progress as a stream the app can run: one attempt, ending when the CLI exits.
fn drive(profile: PathBuf, id: &'static str, cancel: CancellationToken, codes: async_channel::Receiver<String>) -> impl Stream<Item = Progress> {
    enum Drive { Start, Run(accounts::SignIn), Done }
    stream::unfold(Drive::Start, move |state| {
        let profile = profile.clone();
        let cancel = cancel.clone();
        let codes = codes.clone();
        async move {
            if cancel.is_cancelled() { return None; }
            match state {
                Drive::Start => match accounts::SignIn::start(&profile, id).await {
                    Ok(sign_in) => Some((Progress::Started, Drive::Run(sign_in))),
                    Err(start) => Some((Progress::Failed(start), Drive::Done)),
                },
                Drive::Run(mut sign_in) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        sign_in.cancel();
                        None
                    }
                    code = codes.recv() => {
                        let code = code.ok()?;
                        let sent = tokio::select! {
                            _ = cancel.cancelled() => return None,
                            result = sign_in.submit(&code) => result.is_ok(),
                        };
                        let notice = if sent { tr("Code sent to the CLI.") } else { tr("The sign-in is no longer waiting for a code.") };
                        Some((Progress::Notice(notice.to_owned()), Drive::Run(sign_in)))
                    }
                    step = sign_in.next() => match step {
                        Step::Event(event) => Some((Progress::Event(event), Drive::Run(sign_in))),
                        Step::Exited(outcome) => Some((Progress::Done(outcome), Drive::Done)),
                    }
                },
                Drive::Done => None,
            }
        }
    })
}
/// The card shows only sign-in state, a provider link and a masked code input.
pub(super) fn card<'a>(attempt: &'a Attempt, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let run = attempt.generation;
    let provider = name(attempt.provider);
    let mut col = column![
        iced::widget::text(crate::tr_format!("Sign in with {name}", "使用 {name} 登录", "使用 {name} 登入", name = provider)).size(14).font(settings::semibold()),
    ].spacing(8);
    match attempt.phase {
        Phase::Starting => col = col.push(text(crate::tr_format!("Starting sign-in for {}…", "正在启动 {} 登录…", "正在啟動 {} 登入…", provider)).size(13).color(p.muted)),
        Phase::Running => col = col.push(text(tr("Waiting for the sign-in to finish…")).size(13).color(p.muted)),
        Phase::Failed => col = col.push(text(attempt.error.clone().unwrap_or_else(|| tr("The sign-in stopped.").into())).size(13).color(Color::from_rgb8(192, 71, 72))),
    }
    if attempt.url.is_some() {
        col = col.push(row![button(text(tr("Open sign-in page")).size(12)).style(button::text).on_press(Message::Account(Action::Open(run)))].spacing(8).align_y(Alignment::Center));
    }
    if attempt.phase != Phase::Failed {
        col = col.push(row![
            crate::wayland::ime_input(text_input(tr("Paste the code the sign-in page shows"), &attempt.code).secure(true).on_input(move |value| Message::Account(Action::Code(run, Code(value))))
                .on_submit(Message::Account(Action::Submit(run))).size(13).padding(6).width(Fill)),
            button(text(tr("Submit code")).size(12)).padding([5, 12]).on_press(Message::Account(Action::Submit(run))),
        ].spacing(6).align_y(Alignment::Center));
    }
    if let Some(notice) = &attempt.notice {
        col = col.push(text(notice.clone()).size(12).color(p.muted));
    }
    let mut actions = row![];
    if attempt.phase == Phase::Failed {
        actions = actions.push(button(text(tr("Try again")).size(12)).padding([5, 12]).on_press(Message::Account(Action::Retry(run))));
    }
    actions = actions.push(button(text(tr("Cancel sign-in")).size(12)).style(button::text).on_press(Message::Account(Action::CancelAttempt(run))));
    col.push(actions).into()
}

#[cfg(test)]
mod tests;
