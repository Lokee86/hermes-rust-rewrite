use super::*;
use crate::{billing_plugin::{AVAILABLE, OFFER, offers}, interaction_tests::{element_texts, isolated_ui_test}, settings::View, slash};

fn typed(app: &mut Mercury, line: &str) -> Vec<String> {
    app.composer = iced::widget::text_editor::Content::with_text(line);
    slash::items(app).into_iter().map(|item| item.name).collect()
}

#[test]
fn only_the_two_billing_commands_depend_on_the_plugin() {
    for command in ["/subscription", "/topup"] {
        assert!(offers(command, true) && !offers(command, false), "{command}");
    }
    assert!(offers("/usage", true) && offers("/usage", false));
}

#[test]
fn commands_navigation_and_offer_follow_the_plugin() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert_eq!(typed(&mut app, "/topup").contains(&"/topup".into()), AVAILABLE);
        assert_eq!(typed(&mut app, "/subscr").contains(&"/subscription".into()), AVAILABLE);
        assert!(typed(&mut app, "/usage").contains(&"/usage".into()), "token usage is not Portal billing");
        assert_eq!(OFFER.is_some(), AVAILABLE);

        let _ = app.update(Message::SettingsView(View::About));
        assert!(slash::run(&mut app, "/usage").is_some());
        assert!(app.settings_view == View::usage());
        assert_eq!(View::usage() == View::Billing, AVAILABLE);

        let _ = app.update(Message::SettingsView(View::About));
        app.banner = None;
        assert!(slash::run(&mut app, "/topup").is_some());
        assert_eq!(app.settings_view == View::Billing, AVAILABLE);
        assert_eq!(app.banner.is_some(), !AVAILABLE, "a typed command says why it does nothing");

        assert!(slash::run(&mut app, "/rollback").is_some());
        assert!(app.settings_view == View::Safety, "its neighbour still opens its own page");

        let _ = app.update(Message::SettingsView(View::Accounts));
        let labels = element_texts(app.view());
        assert_eq!(labels.iter().any(|label| label == "Billing"), AVAILABLE);
        assert!(labels.iter().any(|label| label == "Accounts"), "provider sign-in stays");
    });
}

#[cfg(not(feature = "portal-billing"))]
#[test]
fn without_the_plugin_no_page_asks_portal_anything() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.portal_connected = true;
        assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none(), "no request starts");
        let labels = element_texts(view(&app));
        assert!(labels.iter().any(|label| label.contains("not part of this build")));
    });
}

#[cfg(feature = "portal-billing")]
mod plugin {
    use super::*;
    use crate::{billing::portal::{begin, settle}, interaction_tests::click_label};
    use mercury_portal_billing_plugin::Overview;

    fn balance(value: &str) -> Overview { Overview::Details(vec![("Credit balance (USD)", value.into())]) }

    fn who(account: &str) -> Option<String> { Some(account.into()) }

    fn session_path() -> std::path::PathBuf {
        mercury_engine::Session::default_dir().unwrap().join("portal-oauth.json")
    }

    fn sign_in(token: &str) -> String {
        use mercury_engine::portal;
        let session = serde_json::json!({
            "access_token": token, "inference_base_url": portal::INFERENCE,
            "expires_at": chrono::Utc::now().timestamp() + 3600, "scope": "inference:invoke"
        });
        std::fs::write(session_path(), session.to_string()).unwrap();
        portal::account_identity().unwrap()
    }

    #[test]
    fn a_reply_shows_only_for_the_account_and_request_it_belongs_to() {
        let mut state = State::default();
        let first = begin(&mut state, who("a")).unwrap();
        assert!(state.loading);
        // Another account signs in elsewhere while the request runs.
        settle(&mut state, first, Ok(("a".into(), balance("5"))), who("b"));
        assert!(!state.loading && state.overview.is_none());

        let mismatched = begin(&mut state, who("b")).unwrap();
        settle(&mut state, mismatched, Ok(("a".into(), balance("5"))), who("b"));
        assert!(!state.loading && state.overview.is_none(), "the response must also name the signed-in account");

        let second = begin(&mut state, who("b")).unwrap();
        settle(&mut state, first, Ok(("b".into(), balance("5"))), who("b"));
        assert!(state.loading && state.overview.is_none(), "an older reply does not end the newer request");
        settle(&mut state, second, Ok(("b".into(), balance("7"))), who("b"));
        assert_eq!(state.overview, Some(Ok(balance("7"))));

        let third = begin(&mut state, who("b")).unwrap();
        assert_eq!(state.overview, Some(Ok(balance("7"))), "the same account keeps its details while they reload");
        settle(&mut state, third, Err("offline".into()), who("b"));
        assert_eq!(state.overview, Some(Err("offline".into())), "an outage replaces the old balance");
        let fourth = begin(&mut state, who("b")).unwrap();
        settle(&mut state, fourth, Err("offline".into()), who("c"));
        assert_eq!(state.overview, None, "one account's error is not another's");
        let fifth = begin(&mut state, who("c")).unwrap();
        settle(&mut state, fifth, Err("offline".into()), None);
        assert_eq!(state.overview, None, "signed out");

        let sixth = begin(&mut state, who("b")).unwrap();
        state.clear();
        assert!(!state.loading);
        settle(&mut state, sixth, Ok(("b".into(), balance("9"))), who("b"));
        assert_eq!(state.overview, None, "a sign-out or new sign-in retires the request");

        let mut state = State::default();
        let before = begin(&mut state, who("b"));
        state.clear();
        assert_ne!(begin(&mut state, who("b")), before, "the next account's request never reuses the old number");
    }

    /// The first account's balance is on screen, or being reloaded, when another account signs in
    /// elsewhere and the page is opened again.
    #[test]
    fn another_accounts_details_are_gone_while_the_new_ones_load() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.portal_connected = true;
            for reloading in [false, true] {
                for reply in [Ok(("b".to_owned(), balance("34"))), Err("offline".to_owned())] {
                    app.billing = State::default();
                    let id = begin(&mut app.billing, who("a")).unwrap();
                    settle(&mut app.billing, id, Ok(("a".into(), balance("12.50"))), who("a"));
                    assert!(element_texts(view(&app)).contains(&"12.50".into()));
                    let old = if reloading { begin(&mut app.billing, who("a")).unwrap() } else { id };

                    let new = begin(&mut app.billing, who("b")).expect("the new account's request does not wait");
                    let labels = element_texts(view(&app));
                    assert!(!labels.contains(&"12.50".into()) && labels.contains(&"Loading…".into()), "{labels:?}");
                    settle(&mut app.billing, old, Ok(("a".into(), balance("12.50"))), who("b"));
                    assert!(app.billing.loading && app.billing.overview.is_none(), "the old reply is ignored");

                    let shown = if reply.is_ok() { "34" } else { "offline" };
                    settle(&mut app.billing, new, reply, who("b"));
                    let labels = element_texts(view(&app));
                    assert!(labels.contains(&shown.into()) && !labels.contains(&"12.50".into()), "{labels:?}");
                }
            }
        });
    }

    #[test]
    fn opening_the_page_drops_the_details_of_an_account_no_longer_signed_in() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            sign_in("fixture-b");
            app.billing.account = who("a");
            app.billing.overview = Some(Ok(balance("12.50")));
            assert_ne!(mercury_engine::portal::account_identity(), who("a"));
            let opened = app.update(Message::SettingsView(View::Billing));
            assert!(app.billing.loading && opened.units() > 0);
            assert!(!element_texts(view(&app)).contains(&"12.50".into()));
        });
    }

    #[test]
    fn reopening_settings_rechecks_the_retained_billing_page() {
        use crate::Screen;
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let a = sign_in("fixture-a");
            let _ = app.update(Message::SettingsView(View::Billing));
            let first = app.billing.request;
            let _ = app.update(Message::Billing(Action::Loaded(first, Ok((a.clone(), balance("12.50"))))));
            assert!(element_texts(view(&app)).contains(&"12.50".into()));
            let _ = app.update(Message::Billing(Action::Refresh));
            let old = app.billing.request;
            let _ = app.update(Message::Navigate(Screen::Chat));

            let b = sign_in("fixture-b");
            let opened = app.update(Message::Navigate(Screen::Provider));
            let new = app.billing.request;
            assert!(opened.units() > 0 && app.billing.loading);
            assert_eq!(app.billing.account.as_ref(), Some(&b));
            assert_ne!(new, old);
            assert!(!element_texts(view(&app)).contains(&"12.50".into()));
            let _ = app.update(Message::Billing(Action::Loaded(old, Ok((a, balance("12.50"))))));
            assert!(app.billing.loading && app.billing.overview.is_none());
            let _ = app.update(Message::Billing(Action::Loaded(new, Ok((b, balance("34.00"))))));
            assert!(element_texts(view(&app)).contains(&"34.00".into()));

            let _ = app.update(Message::Navigate(Screen::Chat));
            std::fs::remove_file(session_path()).unwrap();
            let _ = app.update(Message::Navigate(Screen::Provider));
            assert!(!app.portal_connected && !app.billing.loading);
            assert!(app.billing.overview.is_none() && app.billing.account.is_none());
            assert!(element_texts(view(&app)).contains(&"Sign in with Nous Portal".into()));
        });
    }

    #[test]
    fn shortcuts_skip_the_retained_billing_page_and_close_menus() {
        use crate::{free_tier, tray};
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            sign_in("fixture-a");
            for (message, target) in [
                (Message::FreeTier(free_tier::Action::SignIn), View::Accounts),
                (Message::Tray(tray::Action::Run(tray::Item::AppUpdate)), View::About),
            ] {
                app.settings_view = View::Billing;
                app.attach_menu = true;
                app.layout_menu = true;
                let _ = app.update(message);
                assert_eq!(app.settings_view, target);
                assert!(!app.attach_menu && !app.layout_menu);
                assert!(app.portal_connected && !app.billing.loading);
            }
        });
    }

    #[test]
    fn opening_the_page_reads_once_and_other_pages_do_not() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = app.update(Message::SettingsView(View::About));
            assert!(!app.billing.loading && !app.portal_connected);
            sign_in("fixture-a");
            let opened = slash::run(&mut app, "/usage").unwrap();
            assert!(app.portal_connected);
            assert!(app.billing.loading && opened.units() > 0);
            assert_eq!(app.update(Message::SettingsView(View::Billing)).units(), 0, "one request at a time");
        });
    }

    #[test]
    fn each_answer_reads_differently_and_no_page_offers_a_purchase() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.portal_connected = true;
            let mut pages = std::collections::BTreeSet::new();
            for overview in [
                Ok(balance("12.50")), Ok(Overview::Empty), Ok(Overview::Ineligible),
                Ok(Overview::SignInAgain), Ok(Overview::Unavailable), Err("Could not load Portal billing".into()),
            ] {
                let again = overview == Ok(Overview::SignInAgain);
                app.billing.overview = Some(overview);
                let labels = element_texts(view(&app));
                assert_eq!(labels.iter().any(|label| label == "Sign in with Nous Portal"), again);
                assert!(labels.iter().any(|label| label == "Refresh billing details"));
                assert!(matches!(click_label(view(&app), "Manage billing in Nous Portal").as_slice(), [Message::Link(url)] if url == "https://portal.nousresearch.com/billing"));
                pages.insert(labels);
            }
            assert_eq!(pages.len(), 6);

            app.billing.loading = true;
            assert!(click_label(view(&app), "Loading…").is_empty(), "one request at a time");
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none());
            app.billing.loading = false;
            app.portal_connected = false;
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none(), "signed out");
            assert!(matches!(click_label(view(&app), "Sign in with Nous Portal").as_slice(), [Message::PortalStart]));
        });
    }
}
