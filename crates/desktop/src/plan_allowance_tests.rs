//! The plan allowance in the status bar popup, from the click to the request and the shown text.
use super::{Mercury, Message, interaction_tests::{click_label, element_texts, isolated_ui_test}, settings, statusbar};
use mercury_engine::accounts::plan_allowance::{Allowance, Reading, Window};
use statusbar::plan_allowance::Action;

fn reading(account: &str, used: f64, limited: bool) -> Reading {
    let window = Window { minutes: Some(300), used, resets_at: None };
    Reading { account: account.into(), allowance: Allowance { plan: Some("plus".into()), windows: vec![window], limited } }
}

fn popup(app: &Mercury) -> Vec<String> { app.plan_allowance().map(element_texts).unwrap_or_default() }

#[test]
fn the_popup_shows_a_limit_and_its_recovery_without_changing_the_provider() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert!(app.plan_allowance().is_none(), "another provider has no plan section");
        app.config = mercury_engine::Config {
            base_url: "https://chatgpt.com/backend-api/codex".into(), model: "gpt-5.5".into(), ..Default::default()
        };
        app.config.api_key.clear();
        assert!(popup(&app).contains(&"Plan allowance".into()));
        assert!(!popup(&app).contains(&"Review fallback models".into()));

        let check = app.statusbar.allowance.begin(Some("a")).unwrap();
        app.statusbar.allowance.settle(check, Ok(reading("a", 100.0, true)), Some("a"));
        let limited = popup(&app);
        assert!(limited.contains(&"plus".into()) && limited.iter().any(|line| line.starts_with("Limit reached")), "{limited:?}");
        let provider = app.config.clone();
        let clicked = click_label(app.plan_allowance().unwrap(), "Review fallback models");
        assert!(matches!(clicked.as_slice(), [Message::SettingsView(settings::View::Models)]));
        for message in clicked { let _ = app.update(message); }
        assert_eq!((app.config.base_url.as_str(), app.config.model.as_str()), (provider.base_url.as_str(), provider.model.as_str()));

        let check = click_label(app.plan_allowance().unwrap(), "Refresh");
        assert!(matches!(check.as_slice(), [Message::Statusbar(statusbar::Action::Allowance(Action::Check))]));
        let request = app.statusbar.allowance.begin(Some("a")).unwrap();
        assert!(click_label(app.plan_allowance().unwrap(), "Loading…").is_empty(), "one check at a time");

        // Confirmed recovery, delivered the way the running check delivers it. Nobody is signed in
        // to this profile, so the answer has no account to belong to and nothing stale remains.
        let _ = app.update(Message::Statusbar(statusbar::Action::Allowance(Action::Checked(request, Ok(reading("a", 1.0, false))))));
        assert!(!app.statusbar.allowance.loading());
        assert!(popup(&app).contains(&"Unavailable. The remaining allowance is unknown.".into()));
    });
}

fn saved_plan_account() -> String {
    let auth = mercury_engine::accounts::upstream_home().unwrap().join("auth.json");
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    let expires = chrono::Utc::now().timestamp() + 3600;
    std::fs::write(&auth, serde_json::json!({"providers":{"openai-codex":{"access_token":"fixture","expires_at":expires}}}).to_string()).unwrap();
    mercury_engine::accounts::plan_allowance::account().unwrap()
}

fn refusal(account: &str, generation: u64) -> super::remote::Update {
    super::remote::Update::Event(serde_json::json!({
        "type":"session.plan_limit", "execution_generation":generation,
        "payload":mercury_engine::accounts::plan_allowance::TurnLimit::new(account)
    }))
}

#[test]
fn a_turn_limit_supersedes_an_older_check_until_the_same_sign_in_recovers() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        let id = saved_plan_account();
        let checked = |request, answer| Message::Statusbar(statusbar::Action::Allowance(Action::Checked(request, answer)));
        let begin = |app: &mut Mercury| app.statusbar.allowance.begin(Some(&id)).unwrap();
        let first = begin(&mut app);
        let _ = app.update(checked(first, Ok(reading(&id, 26.0, false))));
        let pending = begin(&mut app);
        app.chat.generation = 7;
        let _ = app.gateway_update(refusal("another-account", 7));
        let _ = app.gateway_update(refusal(&id, 6));
        assert!(app.statusbar.allowance.loading() && !app.statusbar.allowance.limited());

        assert_eq!(app.statusbar.allowance.plan(), "plus");
        assert_eq!(app.gateway_update(refusal(&id, 7)).units(), 0);
        assert_eq!(app.statusbar.allowance.plan(), "", "a turn refusal invalidates a healthy reading");
        let _ = app.update(checked(pending, Ok(reading(&id, 30.0, false))));
        assert!(!app.statusbar.allowance.loading());
        let failed = begin(&mut app);
        let _ = app.update(checked(failed, Err("offline".into())));
        let shown = popup(&app);
        assert!(shown.iter().any(|s| s.starts_with("ChatGPT limited a request")), "{shown:?}");
        assert!(shown.contains(&"Review fallback models".into()) && shown.contains(&"offline".into()));
        assert!(!shown.iter().any(|s| s.contains("% used")));

        let recovery = begin(&mut app);
        let _ = app.update(checked(recovery, Ok(reading(&id, 2.0, false))));
        let shown = popup(&app);
        assert!(shown.iter().any(|s| s.contains("2% used")), "{shown:?}");
        assert!(!shown.contains(&"Review fallback models".into()) && !app.statusbar.allowance.limited());

        let limited = begin(&mut app);
        let _ = app.update(checked(limited, Ok(reading(&id, 100.0, true))));
        let _ = app.gateway_update(refusal(&id, 7));
        assert_eq!(app.statusbar.allowance.plan(), "plus", "a confirmed limit keeps its details");
    });
}

#[test]
fn opening_the_popup_asks_only_for_a_signed_in_plan() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        let opened = app.update(Message::Statusbar(statusbar::Action::Context));
        assert_eq!(app.statusbar.menu, Some(statusbar::Menu::Context));
        assert_eq!(opened.units(), 0, "no request without a sign-in");
        assert!(!app.statusbar.allowance.loading());

        saved_plan_account();
        assert_eq!(app.statusbar_action(statusbar::Action::Tick).units(), 0, "a tick must not check the plan");
        let closed = app.update(Message::Statusbar(statusbar::Action::Context));
        assert_eq!((app.statusbar.menu, closed.units()), (None, 0), "closing asks nothing");
        let opened = app.update(Message::Statusbar(statusbar::Action::Context));
        assert!(opened.units() > 0 && app.statusbar.allowance.loading());
        let again = app.update(Message::Statusbar(statusbar::Action::Allowance(Action::Check)));
        assert_eq!(again.units(), 0, "one check at a time");

        // A typed key is billed per token and has no plan.
        app.statusbar.allowance = Default::default();
        app.config.api_key = "typed".into();
        assert_eq!(app.update(Message::Statusbar(statusbar::Action::Allowance(Action::Check))).units(), 0);
    });
}

#[test]
fn a_delayed_local_refusal_clears_the_previous_sign_in_after_sign_out() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        assert!(!app.chat.is_remote() && app.local_plan_account().is_none());
        let check = app.statusbar.allowance.begin(Some("previous")).unwrap();
        app.statusbar.allowance.settle(check, Ok(reading("previous", 100.0, true)), Some("previous"));
        app.statusbar.allowance.begin(Some("previous")).unwrap();
        let _ = app.gateway_update(refusal("previous", app.chat.generation));
        assert!(!app.statusbar.allowance.loading() && !app.statusbar.allowance.limited());
        assert_eq!(app.statusbar.allowance.plan(), "");
    });
}

#[test]
fn a_remote_chat_never_shows_this_computers_plan() {
    isolated_ui_test(|| {
        use super::connections::{Action, Mode};
        let (mut app, _boot) = Mercury::new();
        for action in [
            Action::Mode(Mode::Remote), Action::Url("https://untrusted.example".into()),
            Action::Token("fixture-token".into()), Action::Save,
        ] {
            let _ = app.update(Message::Connection(action));
        }
        assert!(app.chat.is_remote());
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        let account = saved_plan_account();
        let id = account.as_str();
        assert!(app.local_plan_account().is_none(), "a remote chat does not own the local sign-in");
        let check = app.statusbar.allowance.begin(Some(id)).unwrap();
        app.statusbar.allowance.settle(check, Ok(reading(id, 100.0, true)), Some(id));
        assert_eq!(app.statusbar.allowance.plan(), "plus");
        let shown = element_texts(app.plan_allowance().expect("the section explains why it is empty"));
        assert!(shown.iter().any(|line| line.starts_with("Unavailable here")), "{shown:?}");
        assert!(!shown.contains(&"plus".into()) && !shown.iter().any(|line| line.contains("limit")), "{shown:?}");
        let failed = app.statusbar.allowance.begin(Some(id)).unwrap();
        app.statusbar.allowance.settle(failed, Err("offline".into()), Some(id));
        let now = chrono::Utc::now();
        let local = |app: &Mercury| statusbar::plan_allowance::lines(&app.statusbar.allowance, true, now);
        let cached = local(&app);
        assert!(cached.contains(&"offline".into()) && cached.iter().any(|line| line.contains("100% used")));
        let _ = app.gateway_update(refusal(id, app.chat.generation));
        assert_eq!(app.statusbar.allowance.plan(), "plus");
        assert_eq!(local(&app), cached, "a remote refusal must leave the local reading and error alone");

        let pending = app.statusbar.allowance.begin(Some(id)).unwrap();
        let _ = app.gateway_update(refusal(id, app.chat.generation));
        assert!(app.statusbar.allowance.loading());
        app.statusbar.allowance.settle(pending, Ok(reading(id, 23.0, false)), Some(id));
        assert!(local(&app).iter().any(|line| line.contains("23% used")));
        assert!(!popup(&app).contains(&"plus".into()));
    });
}

#[test]
fn a_cached_quota_warning_survives_a_rejected_usage_check_until_recovery() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        let id = saved_plan_account();
        app.chat.generation = 3;
        let _ = app.gateway_update(refusal(&id, 3));
        assert!(app.statusbar.allowance.limited(), "the turn refusal is cached");
        let check = app.statusbar.allowance.begin(Some(&id)).unwrap();
        let rejected = Message::Statusbar(statusbar::Action::Allowance(Action::Checked(
            check, Err("The plan allowance check returned HTTP 401".into()),
        )));
        let _ = app.update(rejected);
        let shown = popup(&app);
        assert!(shown.iter().any(|line| line.starts_with("ChatGPT limited a request")), "{shown:?}");
        assert!(shown.iter().any(|line| line.contains("HTTP 401")), "{shown:?}");
        assert!(!shown.iter().any(|line| line.contains("% used")), "{shown:?}");

        let recovery = app.statusbar.allowance.begin(Some(&id)).unwrap();
        let recovered = Message::Statusbar(statusbar::Action::Allowance(Action::Checked(
            recovery, Ok(reading(&id, 4.0, false)),
        )));
        let _ = app.update(recovered);
        let shown = popup(&app);
        assert!(shown.iter().any(|line| line.contains("4% used")), "{shown:?}");
        assert!(!app.statusbar.allowance.limited() && !shown.contains(&"Review fallback models".into()));
    });
}

#[test]
fn compact_needs_idle_history_and_only_opening_resources_samples_the_gpu() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let compact = |app: &Mercury| click_label(app.statusbar_popup(statusbar::Menu::Context), "Compact conversation");
        assert!(compact(&app).is_empty());
        app.history.turns.push(mercury_engine::Turn {
            message_times: vec![], prompt: "a prior question".into(), context: String::new(),
            model: "fixture".into(), attachments: vec![], entries: vec![], status: mercury_engine::Status::Running,
        });
        assert!(matches!(compact(&app).as_slice(), [Message::Statusbar(statusbar::Action::Compact)]));
        app.running = true;
        assert!(compact(&app).is_empty());
        assert!(app.statusbar_action(statusbar::Action::Resources).units() > 0);
        assert_eq!(app.statusbar_action(statusbar::Action::Gpu(None)).units(), 0);
        assert_eq!(app.statusbar_action(statusbar::Action::Resources).units(), 0);
    });
}
