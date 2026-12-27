//! The Nous free tier in the desktop: the first launch reserves and claims the welcome trial, the
//! rail carries the standing Sign in (portal-free-tier-sign-in.tsx), the availability notice shows
//! once, and a browser check the account service asks for opens in the user's browser.
//! The engine (`mercury_engine::free_tier`) owns the identity; this is only its chrome.
use crate::i18n::tr;
use super::{Mercury, Message, settings};
use mercury_engine::{Config, free_tier::{FreeTier, Install, Status}, portal};
use iced::{Subscription, Task};
use serde_json::{Value, json};
use std::{fmt, time::Duration};

#[derive(Clone)]
pub enum Action {
    Claimed(Result<Status, String>),
    Refresh,
    SignIn,
    /// While a free-tier turn runs: ask the gateway whether it is waiting on a browser check.
    Poll,
    Polled(Result<Value, String>),
}
impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Claimed(_) => "FreeTierClaimed", Self::Refresh => "FreeTierRefresh", Self::SignIn => "FreeTierSignIn",
            Self::Poll => "FreeTierPoll", Self::Polled(_) => "FreeTierPolled",
        })
    }
}

#[derive(Default)]
pub struct State {
    pub status: Option<Status>,
    /// The check last put in front of the user, so each attempt opens once.
    opened: Option<(String, u32)>,
    pub(super) shown_offer: Option<&'static str>,
}

impl State {
    /// A signed-out user who should see the standing Sign in: the free tier carries inference, or an
    /// identity exists without it.
    pub fn sign_in_open(&self) -> bool { self.status.as_ref().is_some_and(|status| status.available || status.has_guest) }
    pub fn show_sign_in(&self, billing: bool) -> bool { billing && self.sign_in_open() }

    pub fn subscription(&self, running: bool) -> Subscription<Message> {
        if running && self.status.as_ref().is_some_and(|status| status.available) {
            iced::time::every(Duration::from_secs(2)).map(|_| Message::FreeTier(Action::Poll))
        } else {
            Subscription::none()
        }
    }
}

/// What the free tier needs to know about this window's provider.
pub fn install(config: &Config) -> Install {
    Install { signed_in: portal::is_available(), provider_configured: !portal::is_portal(&config.base_url) || !config.api_key.is_empty() }
}

/// This OS user's first launch (an empty data directory): reserve the trial before the app writes
/// anything there.
pub fn reserve_on_first_launch() {
    let Ok(dir) = mercury_engine::Session::default_dir() else { return };
    if std::fs::read_dir(&dir).map_or(true, |mut entries| entries.next().is_none())
        && let Ok(tier) = FreeTier::local() {
        let _ = tier.reserve();
    }
}

pub(super) fn start(app: &mut Mercury) -> Task<Message> {
    let (state, claim) = boot(&app.config);
    app.free_tier = state;
    super::billing::sync(app);
    claim
}

/// Read the status, and claim the trial when nothing blocks it. The claim is a task, so it runs
/// only in the real app (never in a scripted capture, which must not reach the account service).
fn boot(config: &Config) -> (State, Task<Message>) {
    let Ok(tier) = FreeTier::local() else { return (State::default(), Task::none()) };
    let install = install(config);
    let status = tier.status(install);
    let captured = cfg!(feature = "ui-test") && std::env::var_os("MERCURY_TEST_CAPTURE").is_some();
    let claim = if status.enabled && !status.has_guest && !captured {
        Task::perform(async move {
            let tier = FreeTier::local().map_err(|error| error.to_string())?;
            tier.claim(install, false).await.map_err(|error| error.to_string())
        }, |result| Message::FreeTier(Action::Claimed(result)))
    } else {
        Task::none()
    };
    (State { status: Some(status), ..State::default() }, claim)
}

#[test]
fn capture_flag_only_suppresses_the_trial_in_ui_test_builds() {
    if !crate::interaction_tests::in_profile_with(&[("MERCURY_TEST_CAPTURE", "1")]) { return; }
    FreeTier::local().unwrap().reserve().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
        base_url: portal::INFERENCE.into(), model: portal::AUTO_MODEL.into(), api_key: String::new() };
    let (state, task) = boot(&config);
    assert!(state.status.unwrap().enabled);
    assert_eq!(iced_runtime::task::into_stream(task).is_none(), cfg!(feature = "ui-test"));
}

pub fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    match action {
        Action::Claimed(Ok(status)) => settle(app, status),
        // A refused claim is reported by `free_tier.status`; the chat shows the provider's own error.
        Action::Claimed(Err(_)) => Task::none(),
        Action::Refresh => match FreeTier::local() {
            Ok(tier) => settle(app, tier.status(install(&app.config))),
            Err(_) => Task::none(),
        },
        Action::SignIn => {
            app.portal_connected = portal::is_available();
            app.update(Message::SettingsView(settings::View::Accounts))
        }
        Action::Poll => match app.chat_connection() {
            Ok(conn) => Task::perform(async move { conn.request("free_tier.status", json!({})).await }, |result| Message::FreeTier(Action::Polled(result))),
            Err(_) => Task::none(),
        },
        Action::Polled(Ok(status)) => {
            let challenge = &status["challenge"];
            if let (Some(url), Some(attempt)) = (challenge["url"].as_str(), challenge["attempt"].as_u64()) {
                let key = (url.to_owned(), attempt as u32);
                if app.free_tier.opened.as_ref() != Some(&key) {
                    app.free_tier.opened = Some(key);
                    app.note(challenge["message"].as_str().unwrap_or(tr("Finish the quick check in your browser.")));
                    return app.update(Message::Link(url.to_owned()));
                }
            }
            Task::none()
        }
        Action::Polled(Err(_)) => Task::none(),
    }
}

/// Keep the answer, and show the availability notice once per identity.
fn settle(app: &mut Mercury, status: Status) -> Task<Message> {
    app.free_tier.status = Some(status);
    super::billing::sync(app);
    Task::none()
}

pub(super) fn sync_offer(app: &mut Mercury) {
    if !app.billing.enabled() {
        if let Some(shown) = app.free_tier.shown_offer.take()
            && app.banner.as_ref().is_some_and(|banner| banner.text == shown)
        {
            app.banner = None;
        }
        return;
    }
    if let Some(status) = &mut app.free_tier.status
        && status.notice_pending
        && let Some(offer) = super::billing_plugin::OFFER
        && let (Some(library), Some(revision)) = (&app.library, app.billing.revision)
    {
        if super::billing_plugin::take_offer(library.root(), revision, || {
            let Ok(tier) = FreeTier::local() else { return false };
            let pending = tier.status(install(&app.config)).notice_pending;
            let shown = pending && tier.ack_notice().unwrap_or(false);
            status.notice_pending = pending && !shown;
            shown
        }) {
            let shown = tr(offer);
            app.free_tier.shown_offer = Some(shown);
            app.note(shown);
        }
    }
}
