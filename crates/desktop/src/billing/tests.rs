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
        let mut guest = app.free_tier.status.clone().unwrap();
        guest.available = true;
        guest.has_guest = true;
        guest.notice_pending = true;
        let _ = app.update(Message::FreeTier(crate::free_tier::Action::Claimed(Ok(guest))));
        assert_eq!(app.free_tier.show_sign_in(app.billing.enabled()), AVAILABLE);
        assert!(!crate::starter::sign_up_required(&app));
        if !AVAILABLE {
            assert!(app.free_tier.status.as_ref().unwrap().notice_pending);
            let _ = app.update(Message::SettingsView(View::Billing));
            assert_eq!(app.settings_view, View::Models);
        }

        let _ = app.update(Message::SettingsView(View::About));
        assert!(slash::run(&mut app, "/usage").is_some());
        assert!(app.settings_view == View::usage(&app));
        assert_eq!(View::usage(&app) == View::Billing, AVAILABLE);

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
        assert_eq!(labels.contains(&"Show Portal billing and free-tier offers".into()), AVAILABLE);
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
                    app.billing.clear();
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
    fn disabling_billing_cancels_the_read_and_ignores_late_replies_across_windows() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let (mut other, _) = Mercury::new();
            let account = sign_in("fixture-a");
            let _ = app.update(Message::SettingsView(View::Billing));
            let _ = other.update(Message::SettingsView(View::Billing));
            let old = app.billing.request;
            let request = app.billing.active.clone().unwrap();
            let other_request = other.billing.active.clone().unwrap();
            let shown = tr(OFFER.unwrap());
            app.note(shown);
            app.free_tier.shown_offer = Some(shown);
            crate::i18n::activate(Some(crate::i18n::Language::Simplified));

            let _ = app.update(Message::Billing(Action::SetEnabled(false)));
            assert!(request.is_aborted() && app.banner.is_none());
            crate::i18n::activate(None);
            assert_eq!(app.settings_view, View::Models);
            assert!(!app.billing.enabled() && !app.billing.loading);
            assert!(app.billing.account.is_none() && app.billing.overview.is_none());
            let disabled = app.billing.request;
            let _ = update(&mut app, Action::Loaded(disabled, Ok((account.clone(), balance("9.00")))));
            assert!(app.billing.account.is_none(), "a disabled page cannot cache the signed-in account");
            assert!(app.billing.overview.is_none());
            crate::sync::tick(&mut other);
            assert!(other_request.is_aborted());
            assert_eq!(other.settings_view, View::Models);
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none());
            let _ = app.update(Message::SettingsView(View::Billing));
            assert_eq!(app.settings_view, View::Models);
            assert!(!app.billing.loading);
            assert!(!element_texts(view(&app)).contains(&"Refresh billing details".into()));

            let _ = app.update(Message::Billing(Action::SetEnabled(true)));
            let _ = app.update(Message::SettingsView(View::Billing));
            let current = app.billing.request;
            assert_ne!(current, old);
            let _ = update(&mut app, Action::Loaded(old, Ok((account.clone(), balance("12.50")))));
            assert!(app.billing.loading && app.billing.overview.is_none());
            let _ = update(&mut app, Action::Loaded(current, Ok((account, balance("4.00")))));
            assert!(element_texts(view(&app)).contains(&"4.00".into()));
        });
    }

    #[test]
    fn a_window_that_misses_both_switches_discards_its_old_balance() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let account = sign_in("fixture");
            let _ = app.update(Message::SettingsView(View::Billing));
            let id = app.billing.request;
            let request = app.billing.active.clone().unwrap();
            let root = app.library.as_ref().unwrap().root();
            crate::billing_plugin::set(root, false).unwrap();
            crate::billing_plugin::set(root, true).unwrap();
            let _ = update(&mut app, Action::Loaded(id, Ok((account, balance("12.50")))));
            assert!(request.is_aborted());
            assert!(app.billing.enabled() && app.billing.overview.is_none());
            assert!(!app.billing.loading);
        });
    }

    #[test]
    fn the_one_time_offer_needs_a_current_and_exclusive_profile_choice() {
        use crate::billing_plugin::{set, take_offer};
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        assert!(take_offer(root, 0, || {
            assert!(!take_offer(root, 0, || panic!("second window claimed the same offer")));
            true
        }));
        set(root, false).unwrap();
        assert!(!take_offer(root, 0, || panic!("disabled offer")));
        set(root, true).unwrap();
        assert!(!take_offer(root, 0, || panic!("stale offer")));
        assert!(take_offer(root, 2, || true));
    }

    #[test]
    fn two_windows_show_a_pending_guest_offer_only_once() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let (mut other, _) = Mercury::new();
            let path = session_path().with_file_name("portal-guest.json");
            std::fs::write(path, br#"{"token":"fixture","welcome_claim":true}"#).unwrap();
            let mut pending = app.free_tier.status.clone().unwrap();
            pending.notice_pending = true;
            for window in [&mut app, &mut other] {
                window.free_tier.status = Some(pending.clone());
                crate::free_tier::sync_offer(window);
                assert!(!window.free_tier.status.as_ref().unwrap().notice_pending);
            }
            assert_eq!(app.free_tier.shown_offer, Some(tr(OFFER.unwrap())));
            assert!(other.free_tier.shown_offer.is_none());
        });
    }

    #[test]
    fn a_busy_profile_keeps_the_offer_pending_until_the_next_sync() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let path = app.library.as_ref().unwrap().root().join("desktop-portal-billing.json");
            let mut guest = app.free_tier.status.clone().unwrap();
            guest.notice_pending = true;
            let guard = crate::credential_files::lock(&path).unwrap();
            let _ = app.update(Message::FreeTier(crate::free_tier::Action::Claimed(Ok(guest))));
            assert!(app.free_tier.status.as_ref().unwrap().notice_pending);
            drop(guard);
            // This profile has no real guest. A retry reconciles the stale claim without an offer.
            crate::sync::tick(&mut app);
            assert!(!app.free_tier.status.as_ref().unwrap().notice_pending);
        });
    }

    #[test]
    fn damaged_switch_settings_prevent_reads_and_are_not_overwritten() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let path = app.library.as_ref().unwrap().root().join("desktop-portal-billing.json");
            std::fs::write(&path, b"broken").unwrap();
            app.portal_connected = true;
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none());
            assert!(!app.billing.enabled());
            let _ = update(&mut app, Action::SetEnabled(true));
            assert!(app.banner.as_ref().unwrap().error);
            assert_eq!(std::fs::read(&path).unwrap(), b"broken");
            std::fs::write(&path, br#"{"revision":2,"disabled":false}"#).unwrap();
            crate::sync::tick(&mut app);
            assert!(app.billing.enabled());
        });
    }

    #[test]
    fn the_profile_switch_survives_restart_without_changing_sign_in_or_chat() {
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let _ = app.update(Message::Billing(Action::SetEnabled(false)));
            let (mut app, _) = Mercury::new();
            assert!(!app.billing.enabled());
            let fresh = tempfile::tempdir().unwrap();
            assert_eq!(crate::billing_plugin::revision(fresh.path()), Some(0));
            for command in ["/subscription", "/topup"] {
                assert!(!typed(&mut app, command).contains(&command.into()));
                assert!(slash::run(&mut app, command).is_some());
                assert_ne!(app.settings_view, View::Billing);
            }
            assert!(slash::run(&mut app, "/usage").is_some());
            assert_eq!(app.settings_view, View::Models);
            let mut guest = app.free_tier.status.clone().unwrap();
            guest.available = true;
            guest.has_guest = true;
            guest.notice_pending = true;
            let _ = app.update(Message::FreeTier(crate::free_tier::Action::Claimed(Ok(guest))));
            assert!(!app.free_tier.show_sign_in(app.billing.enabled()));
            assert!(app.free_tier.status.as_ref().unwrap().notice_pending);
            assert!(!crate::starter::sign_up_required(&app));
            let _ = app.update(Message::FreeTier(crate::free_tier::Action::SignIn));
            assert_eq!(app.settings_view, View::Accounts);
            let labels = element_texts(app.view());
            assert!(!labels.contains(&"Billing".into()));
            assert!(labels.contains(&"Show Portal billing and free-tier offers".into()));
            let _ = app.update(Message::Billing(Action::SetEnabled(true)));
            assert!(app.free_tier.show_sign_in(app.billing.enabled()));
            assert!(typed(&mut app, "/topup").contains(&"/topup".into()));
            app.library = None;
            let labels = element_texts(settings::page(&app, View::Accounts, false).1);
            assert!(!labels.contains(&"Show Portal billing and free-tier offers".into()));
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
            let superseded = app.billing.active.clone().unwrap();
            assert!(!superseded.is_aborted());
            let _ = app.update(Message::Navigate(Screen::Chat));

            let b = sign_in("fixture-b");
            let opened = app.update(Message::Navigate(Screen::Provider));
            let new = app.billing.request;
            assert!(superseded.is_aborted(), "switching accounts cancels the first read");
            assert!(!app.billing.active.as_ref().unwrap().is_aborted());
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
