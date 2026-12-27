//! See stock agent/billing_view.py and app/settings/billing. The page belongs to the optional
//! `portal-billing` plugin, which reads the reply. A build without it asks Portal nothing.
use crate::i18n::tr;
use super::{Mercury, Message, settings};
use crate::appearance::text;
use iced::{Element, Task};

#[cfg(feature = "portal-billing")]
pub(super) use portal::{Action, State, update, view};
#[cfg(not(feature = "portal-billing"))]
pub(super) use absent::{Action, State, update, view};

impl State {
    pub(crate) fn enabled(&self) -> bool {
        self.revision.is_some()
    }
}

pub(super) fn sync(app: &mut Mercury) {
    let revision = app.library.as_ref().and_then(|lib| crate::billing_plugin::revision(lib.root()));
    if revision != app.billing.revision {
        app.billing.clear();
        app.billing.revision = revision;
    }
    crate::free_tier::sync_offer(app);
    if !app.billing.enabled() && app.settings_view == settings::View::Billing {
        app.settings_view = settings::View::Models;
    }
}

#[cfg(feature = "portal-billing")]
mod portal {
    use super::*;
    use crate::ui;
    use iced::{Fill, widget::{button, column, row}};
    use mercury_portal_billing_plugin::Overview;

    #[derive(Default)]
    pub(crate) struct State {
        pub(crate) revision: Option<u64>,
        pub(in crate::billing) request: u64,
        pub(in crate::billing) loading: bool,
        pub(in crate::billing) active: Option<iced::task::Handle>,
        /// The sign-in that `overview` and a running request belong to.
        pub(in crate::billing) account: Option<String>,
        pub(in crate::billing) overview: Option<Result<Overview, String>>,
    }

    #[derive(Clone)]
    pub(crate) enum Action {
        SetEnabled(bool),
        Refresh,
        Loaded(u64, Reply),
    }

    /// The sign-in a reply was read with and what it said, or why nothing was read.
    type Reply = Result<(String, Overview), String>;

    impl State {
        /// Forget the shown account. A reply still on its way belongs to the previous one.
        pub fn clear(&mut self) {
            if let Some(active) = &self.active { active.abort(); }
            *self = Self { revision: self.revision, request: self.request.wrapping_add(1), ..Self::default() };
        }
    }

    pub(crate) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
        if !matches!(action, Action::SetEnabled(_)) {
            sync(app);
        }
        match action {
            Action::SetEnabled(on) => {
                if let Some(library) = &app.library
                    && let Err(error) = crate::billing_plugin::set(library.root(), on)
                {
                    app.error(error);
                }
                sync(app);
                Task::none()
            }
            _ if !app.billing.enabled() => Task::none(),
            Action::Refresh if app.portal_connected => {
                let (Some(library), Some(revision)) = (&app.library, app.billing.revision) else { return Task::none() };
                let current = mercury_engine::portal::account_identity();
                let Some(id) = begin(&mut app.billing, current) else { return Task::none() };
                let (task, handle) = Task::perform(fetch(library.root().to_owned(), revision), move |reply| {
                    Message::Billing(Action::Loaded(id, reply))
                }).abortable();
                app.billing.active = Some(handle);
                task
            }
            Action::Refresh => {
                app.billing.clear();
                Task::none()
            }
            Action::Loaded(id, reply) => {
                let current = mercury_engine::portal::account_identity();
                settle(&mut app.billing, id, reply, current.filter(|_| app.portal_connected));
                Task::none()
            }
        }
    }

    /// Start a request for the account signed in now, unless one is running for it. Another account's
    /// details and request go first, so they never show while the new ones load.
    pub(in crate::billing) fn begin(state: &mut State, current: Option<String>) -> Option<u64> {
        if state.account != current {
            state.clear();
            state.account = current;
        }
        if state.loading { return None; }
        state.loading = true;
        state.request = state.request.wrapping_add(1);
        Some(state.request)
    }

    #[test]
    fn a_queued_read_must_match_the_current_billing_revision() {
        crate::interaction_tests::isolated_ui_test(|| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let old = crate::billing_plugin::revision(root).unwrap();
            crate::billing_plugin::set(root, false).unwrap();
            crate::billing_plugin::set(root, true).unwrap();
            let result = iced::futures::executor::block_on(fetch(root.to_owned(), old));
            assert_eq!(result.err().as_deref(), Some("Portal billing request canceled."));
        });
    }

    async fn fetch(root: std::path::PathBuf, revision: u64) -> Reply {
        let reply = mercury_engine::portal::billing_state_if(|| {
            crate::billing_plugin::revision(&root) == Some(revision)
        }).await.map_err(|error| error.to_string())?;
        Ok((reply.account, mercury_portal_billing_plugin::overview(reply.status, &reply.body)))
    }

    /// Show a reply only for the latest request and the account signed in now, which another window or
    /// the command line can change while the request runs.
    pub(in crate::billing) fn settle(state: &mut State, id: u64, reply: Reply, current: Option<String>) {
        if id != state.request { return; }
        state.loading = false;
        state.active = None;
        let same = current.is_some() && state.account == current;
        state.overview = match reply {
            Ok((account, overview)) => (same && Some(account) == current).then_some(Ok(overview)),
            Err(error) => same.then_some(Err(error)),
        };
        state.account = current;
    }

    pub(crate) fn view(app: &Mercury) -> Element<'_, Message> {
        let state = &app.billing;
        if !state.enabled() {
            return settings::settings_content(text(tr(crate::billing_plugin::ABSENT)).size(13).into());
        }
        let p = ui::palette(app.dark);
        if !app.portal_connected {
            return settings::settings_content(sign_in(tr("Sign in to see your Nous account balance and billing settings.")));
        }
        let mut body = column![].spacing(15);
        match &state.overview {
            Some(Ok(overview)) => body = body.push(summary(overview)),
            Some(Err(error)) => body = body.push(text(error.as_str()).size(13)),
            None => {}
        }
        let label = if state.loading { tr("Loading…") } else { tr("Refresh billing details") };
        body = body.push(row![
            button(text(label).size(13)).on_press_maybe((!state.loading).then_some(Message::Billing(Action::Refresh))),
            button(text(tr("Manage billing in Nous Portal")).size(13)).on_press(Message::Link("https://portal.nousresearch.com/billing".into())),
        ].spacing(8))
            .push(text(tr("Only the account details available to your role are shown.")).size(12).color(p.muted));
        settings::settings_content(body.into())
    }

    fn sign_in(why: &'static str) -> Element<'static, Message> {
        column![text(why).size(13), button(text(tr("Sign in with Nous Portal")).size(13)).on_press(Message::PortalStart)].spacing(15).into()
    }

    fn summary(overview: &Overview) -> Element<'_, Message> {
        let line = |words| text(words).size(13).into();
        match overview {
            Overview::Details(rows) => rows.iter().fold(column![].spacing(15), |rows, (label, value)| {
                rows.push(row![text(*label).size(13).width(Fill), text(value.as_str()).size(13)])
            }).into(),
            Overview::Empty => line(tr("No billing details are available for this account.")),
            Overview::Ineligible => line(tr("This account or role cannot view billing. Ask an organization owner, or open Nous Portal.")),
            Overview::SignInAgain => sign_in(tr("Nous Portal did not accept this sign-in. Sign in again to see billing.")),
            Overview::Unavailable => line(tr("Billing could not be loaded. Your balance is unknown, not zero. Try again shortly.")),
        }
    }
}

#[cfg(not(feature = "portal-billing"))]
mod absent {
    use super::*;
    use crate::billing_plugin::ABSENT;

    #[derive(Default)]
    pub(crate) struct State {
        pub(crate) revision: Option<u64>,
    }

    impl State {
        pub fn clear(&mut self) {}
    }

    pub(crate) enum Action {
        Refresh,
    }

    // The default build, which the mutation check compiles, has the plugin and not this module.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn update(_: &mut Mercury, action: Action) -> Task<Message> {
        match action { Action::Refresh => Task::none() }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn view(_: &Mercury) -> Element<'_, Message> {
        settings::settings_content(text(tr(ABSENT)).size(13).into())
    }
}

#[cfg(test)]
mod tests;
