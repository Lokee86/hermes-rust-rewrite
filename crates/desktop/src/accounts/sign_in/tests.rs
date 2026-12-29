use super::*;

fn attempt(profile: &str, generation: u64) -> Attempt {
    let (codes, _codes_in) = async_channel::bounded(1);
    Attempt {
        profile: PathBuf::from(profile), provider: "claude-code", generation, phase: Phase::Running,
        url: None, code: String::new(), error: None, notice: None, cancel: CancellationToken::new(), codes,
    }
}

#[test]
fn an_attempt_answers_only_for_its_own_profile_and_generation() {
    let attempt = attempt("/srv/one", 7);
    assert!(attempt.owns(Path::new("/srv/one"), 7));
    assert!(!attempt.owns(Path::new("/srv/two"), 7), "another profile never inherits an attempt");
    assert!(!attempt.owns(Path::new("/srv/one"), 8), "a late reply from an older attempt is dropped");
    assert!(!attempt.owns(Path::new("/srv/one"), 0));
}

#[test]
fn a_new_attempt_stops_the_one_it_replaces() {
    let mut state = State::default();
    let (first, cancel, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    assert!(!cancel.is_cancelled());
    let (second, _, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    assert!(cancel.is_cancelled(), "the CLI of the replaced attempt is stopped");
    assert!(second > first, "each attempt takes a new owner token");
    assert_eq!(state.attempt.as_ref().unwrap().generation, second);
}

#[test]
fn ending_an_attempt_stops_its_cli_and_clears_it() {
    let mut state = State::default();
    let (_, cancel, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    stop(&mut state.attempt);
    assert!(cancel.is_cancelled());
    assert!(state.attempt.is_none());
    stop(&mut state.attempt);
    assert!(cancel.is_cancelled());
}

#[test]
fn a_replaced_attempt_gets_no_more_codes() {
    let mut state = State::default();
    let (_, _, old_codes) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    let (_, _, new_codes) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    state.attempt.as_mut().unwrap().codes.try_send("ABCD".into()).unwrap();
    assert!(old_codes.try_recv().is_err(), "the replaced attempt's channel is closed");
    assert_eq!(new_codes.try_recv().unwrap(), "ABCD");
}

#[test]
fn late_messages_and_a_remote_viewer_cannot_inherit_an_attempt() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let id = "claude-code";
        let provider = accounts::provider(id).unwrap();
        let (old, _, _) = replace(&mut app.accounts, root.clone(), id);
        let (run, cancel, codes) = replace(&mut app.accounts, root.clone(), id);
        let done = Progress::Done(Outcome::SignedIn(accounts::Status { logged_in: true, source: "CLI sign-in".into() }));
        let _ = super::super::update(&mut app, Action::Progress(old, done.clone()));
        checked(&mut app, old, root.clone(), id, true, None);
        assert!(!status(&app, provider).logged_in);
        let _ = super::super::update(&mut app, Action::Code(old, Code("stale".into())));
        submit(&mut app.accounts, run);
        assert!(codes.try_recv().is_err());
        let code = Action::Code(run, Code("private-code".into()));
        let debug = format!("{code:?}");
        assert!(debug.contains("[redacted]") && !debug.contains("private-code"));
        let _ = super::super::update(&mut app, code);
        submit(&mut app.accounts, old);
        assert!(codes.try_recv().is_err());
        submit(&mut app.accounts, run);
        assert_eq!(codes.try_recv().unwrap(), "private-code");
        assert!(app.accounts.attempt.as_ref().unwrap().code.is_empty());
        app.connections.config.mode = crate::connections::Mode::Remote;
        let _ = super::super::update(&mut app, Action::Progress(run, done));
        assert!(cancel.is_cancelled());
        assert!(app.accounts.attempt.is_none());
        assert!(!status(&app, provider).logged_in);
        let _ = super::super::update(&mut app, Action::External(id));
        assert!(app.accounts.attempt.is_none());
        checked(&mut app, run, root, id, true, None);
        assert!(app.accounts.cli_account.is_none());
    });
}

#[test]
fn gateway_shutdown_and_device_login_cancel_the_active_cli() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let id = "claude-code";
        let (_, cancel, _) = replace(&mut app.accounts, root.clone(), id);
        let _ = app.update(Message::LocalGateway(crate::local_gateway::Action::Stop));
        assert!(cancel.is_cancelled());
        assert!(app.accounts.attempt.is_none());
        let (_, cancel, _) = replace(&mut app.accounts, root.clone(), id);
        let _ = app.gateway_update(crate::remote::Update::Offline("closed".into()));
        assert!(cancel.is_cancelled());
        let (_, cancel, _) = replace(&mut app.accounts, root, id);
        let _ = super::super::update(&mut app, Action::Start("openai-codex"));
        assert!(cancel.is_cancelled());
        assert_eq!(app.accounts.starting, Some("openai-codex"));
        assert!(app.accounts.attempt.is_none());
    });
}

#[test]
fn the_account_card_only_reports_the_current_profile_and_attempt() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let id = "claude-code";
        let provider = accounts::provider(id).unwrap();
        let (run, _, _) = replace(&mut app.accounts, root.clone(), id);
        let _ = progress(&mut app, run, Progress::Done(Outcome::Unconfirmed));
        assert_eq!(app.accounts.attempt.as_ref().unwrap().phase, Phase::Failed);
        assert!(!status(&app, provider).logged_in);
        let (run, _, _) = replace(&mut app.accounts, root.clone(), id);
        let result = Outcome::SignedIn(accounts::Status { logged_in: true, source: "CLI sign-in".into() });
        let _ = progress(&mut app, run, Progress::Done(result));
        assert!(app.accounts.attempt.is_none());
        assert!(status(&app, provider).logged_in);
        let notice = app.accounts.notice.as_deref().unwrap();
        assert!(notice.contains(tr(provider.name)) && notice.contains(tr("CLI sign-in")));
        checked(&mut app, run, root.join("other"), id, false, None);
        assert!(status(&app, provider).logged_in);
        checked(&mut app, run, root, id, false, Some(true));
        assert!(!status(&app, provider).logged_in);
    });
}

#[test]
fn sign_in_card_distinguishes_provider_login_from_terminal_and_retry() {
    use crate::interaction_tests::{click_label, element_texts};
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let id = "claude-code";
        let provider = accounts::provider(id).unwrap();
        app.accounts.show_all = true;
        let labels = element_texts(super::super::view(&app));
        assert!(labels.iter().any(|line| line == tr(provider.description)), "{labels:?}");
        assert!(labels.iter().any(|line| line.contains("qwen") && line.contains("terminal")));
        assert!(labels.iter().all(|line| !line.contains(provider.cli_command)));
        let click = |app: &Mercury| click_label(super::super::view(app), tr(provider.name));
        assert!(matches!(click(&app).as_slice(), [Message::Account(Action::External("claude-code"))]));
        app.accounts.signing_out = true;
        assert!(click(&app).is_empty());
        app.accounts.signing_out = false;
        app.connections.config.mode = crate::connections::Mode::Remote;
        assert!(click(&app).is_empty());
        app.connections.config.mode = crate::connections::Mode::Local;
        app.accounts.starting = Some("openai-codex");
        assert!(click(&app).is_empty());
        let _ = begin(&mut app, id);
        assert!(app.accounts.attempt.is_none());
        app.accounts.starting = None;
        let _ = super::super::update(&mut app, Action::External(id));
        let run = app.accounts.run;
        assert_eq!(refresh(&mut app, None).units(), 0, "do not refresh over a pending login");
        let _ = progress(&mut app, run, Progress::Started);
        let _ = progress(&mut app, run, Progress::Event(accounts::Event { url: "https://claude.ai/oauth/authorize".into() }));
        let labels = element_texts(super::super::view(&app));
        for label in ["Open sign-in page", "Submit code", "Cancel sign-in"] {
            assert!(labels.iter().any(|line| line == tr(label)), "{labels:?}");
        }
        assert!(!labels.iter().any(|line| line == tr("Try again")));
        let _ = progress(&mut app, run, Progress::Done(Outcome::Failed { code: Some(37), message: None }));
        let labels = element_texts(super::super::view(&app));
        assert!(labels.iter().any(|line| line.contains(tr(provider.name)) && line.contains("37")));
        let _ = progress(&mut app, run, Progress::Done(Outcome::Failed {
            code: Some(3), message: Some("Login failed: the server said no.".into()),
        }));
        let labels = element_texts(super::super::view(&app));
        assert!(labels.iter().any(|line| line.contains("Login failed: the server said no.")));
        assert!(labels.iter().all(|line| line != tr("Submit code") && line != tr("Open sign-in page")));
        let retry = click_label(super::super::view(&app), tr("Try again"));
        assert!(matches!(retry.as_slice(), [Message::Account(Action::Retry(n))] if *n == run));
        let _ = super::super::update(&mut app, Action::Retry(run));
        let new = app.accounts.run;
        assert!(new > run);
        let _ = super::super::update(&mut app, Action::CancelAttempt(run));
        assert!(app.accounts.attempt.is_some());
        let _ = super::super::update(&mut app, Action::CancelAttempt(new));
        assert!(app.accounts.attempt.is_none());
    });
}

#[test]
fn sign_out_checks_the_account_and_preserves_an_unconfirmed_status() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let id = "claude-code";
        let provider = accounts::provider(id).unwrap();
        let _ = refresh(&mut app, Some(id));
        assert!(!app.accounts.signing_out);
        app.accounts.cli_account = Some((root.clone(), id));
        let _ = refresh(&mut app, Some("other"));
        assert!(!app.accounts.signing_out);
        let old = app.accounts.run;
        let _ = super::super::update(&mut app, Action::Disconnect(id));
        let run = app.accounts.run;
        assert!(run > old && app.accounts.signing_out);
        assert_eq!(refresh(&mut app, None).units(), 0, "do not refresh over a pending logout");
        let _ = super::super::update(&mut app, Action::Start("openai-codex"));
        assert!(app.accounts.starting.is_none());
        let _ = super::super::update(&mut app, Action::Checked(run, root.clone(), id, true, Some(true)));
        assert!(!app.accounts.signing_out && status(&app, provider).logged_in);
        assert_ne!(refresh(&mut app, None).units(), 0);
        assert!(app.accounts.error.is_some());
        app.accounts.error = None;
        checked(&mut app, run, root.clone(), id, false, Some(false));
        assert!(app.accounts.error.is_some());
        checked(&mut app, run, root, id, true, None);
        app.connections.config.mode = crate::connections::Mode::Remote;
        assert!(!status(&app, provider).logged_in);
        retain_local(&mut app);
        assert!(app.accounts.cli_account.is_none());
    });
}

fn install_cli_sign_in(id: &str) -> (PathBuf, String) {
    let cli = accounts::upstream_home().unwrap();
    std::fs::create_dir_all(&cli).unwrap();
    let path = cli.join("auth.json");
    let contents =
        serde_json::json!({"providers": {id: {"tokens": {"access_token": "fixture-cli"}}}})
            .to_string();
    std::fs::write(&path, &contents).unwrap();
    (path, contents)
}

fn assert_saved_accounts(path: &Path, expected: serde_json::Value) {
    let contents = std::fs::read_to_string(path).unwrap();
    let plain = mercury_engine::secret::unseal(contents.trim()).unwrap();
    // Do not print either credential store on failure.
    assert!(
        serde_json::from_str::<serde_json::Value>(&plain).unwrap() == expected,
        "the local store should contain only the unchanged neighbouring account"
    );
}

#[test]
fn disconnect_removes_the_saved_sign_in_then_reports_the_cli_owner() {
    use serde_json::json;
    use std::fs;

    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let id = "xai-oauth";
        let provider = accounts::provider(id).unwrap();
        let (external, borrowed) = install_cli_sign_in(id);
        let saved = mercury_engine::Session::default_dir()
            .unwrap()
            .join("accounts-oauth.json");
        let neighbour = json!({"access_token": "fixture-other"});
        let local = json!({id: {"access_token": "fixture-local"}, "minimax-oauth": neighbour});
        fs::write(&saved, local.to_string()).unwrap();
        assert_eq!(status(&app, provider).source, "Signed in here");

        app.accounts.error = Some("prior error".into());
        let _ = app.update(Message::Account(Action::Disconnect(id)));
        assert!(app.accounts.error.is_none(), "saved sign-in removal failed");
        let removed = format!("{} was removed.", provider.name);
        assert!(
            app.accounts.notice.as_deref() == Some(removed.as_str()),
            "expected a removal notice for the selected account"
        );
        assert_saved_accounts(&saved, json!({"minimax-oauth": neighbour}));
        assert_eq!(status(&app, provider).source, "upstream CLI");

        // With no local grant left, the same action must leave the CLI signed in.
        let _ = app.update(Message::Account(Action::Disconnect(id)));
        assert!(app.accounts.notice.is_none());
        let guidance = format!(
            "{} is signed in through its own CLI — sign out there.",
            provider.name
        );
        assert!(
            app.accounts.error.as_deref() == Some(guidance.as_str()),
            "expected instructions to sign out through the CLI"
        );
        assert_eq!(status(&app, provider).source, "upstream CLI");
        assert!(
            fs::read_to_string(external).unwrap() == borrowed,
            "CLI credentials changed"
        );
        assert_saved_accounts(&saved, json!({"minimax-oauth": neighbour}));
    });
}

#[test]
fn removing_an_expired_local_sign_in_reveals_the_cli_without_signing_it_out() {
    use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};
    use serde_json::json;
    use std::fs;

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let id = "xai-oauth";
        let provider = accounts::provider(id).unwrap();
        let (external, borrowed) = install_cli_sign_in(id);

        let saved = mercury_engine::Session::default_dir()
            .unwrap()
            .join("accounts-oauth.json");
        let neighbour = json!({"access_token": "fixture-other", "metadata": {"keep": true}});
        let local = json!({
            id: {"access_token": "fixture-expired", "expires_at": 0},
            "minimax-oauth": neighbour
        });
        fs::write(&saved, local.to_string()).unwrap();
        assert!(!status(&app, provider).logged_in);
        let retry = click_label(super::super::view(&app), tr("Sign in again"));
        assert!(matches!(
            retry.as_slice(),
            [Message::Account(Action::Start("xai-oauth"))]
        ));
        app.accounts.starting = Some(id);
        for label in ["Sign in again", "Remove"] {
            assert!(click_label(super::super::view(&app), tr(label)).is_empty());
        }
        app.accounts.starting = None;
        let messages = click_label(super::super::view(&app), tr("Remove"));
        assert!(
            matches!(
                messages.as_slice(),
                [Message::Account(Action::ForgetSaved(_))]
            ),
            "Remove must dispatch a single saved sign-in removal"
        );
        app.accounts.error = Some("prior error".into());
        for message in messages {
            let _ = app.update(message);
        }
        // Keep account errors and the contents of both credential files out of failure logs.
        assert!(
            app.accounts.error.is_none(),
            "removing the expired local sign-in failed"
        );
        assert!(status(&app, provider).logged_in);
        assert_eq!(status(&app, provider).source, "upstream CLI");
        let labels = element_texts(super::super::view(&app));
        assert!(labels.iter().any(|text| text.contains("upstream CLI")));
        assert!(!labels.iter().any(|text| text == tr("Remove")));
        assert!(
            fs::read_to_string(external).unwrap() == borrowed,
            "removing a local sign-in changed the upstream CLI credentials"
        );
        assert_saved_accounts(&saved, json!({"minimax-oauth": neighbour}));
    });
}

#[test]
fn accounts_offer_sign_in_only_when_a_saved_sign_in_cannot_renew() {
    use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};
    use serde_json::json;
    use std::fs;

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let id = "xai-oauth";
        let provider = accounts::provider(id).unwrap();
        let saved = mercury_engine::Session::default_dir()
            .unwrap()
            .join("accounts-oauth.json");
        let store = |value: serde_json::Value| fs::write(&saved, value.to_string()).unwrap();

        // An expired access token with a refresh token is still a usable sign-in.
        store(json!({ id: {"access_token": "old", "expires_at": 0, "refresh_token": "can-renew"} }));
        assert!(status(&app, provider).logged_in, "a refreshable sign-in is still authorized");
        let labels = element_texts(super::super::view(&app));
        assert!(!labels.iter().any(|line| line == tr("Sign in again")), "{labels:?}");
        assert!(!labels.iter().any(|line| line == tr("Remove")), "{labels:?}");

        // Only an exhausted sign-in without a refresh token offers sign-in again.
        store(json!({ id: {"access_token": "old", "expires_at": 0} }));
        assert!(!status(&app, provider).logged_in);
        let labels = element_texts(super::super::view(&app));
        assert!(labels.iter().any(|line| line == tr("Sign in again")) && labels.iter().any(|line| line == tr("Remove")), "{labels:?}");
        let click = click_label(super::super::view(&app), tr("Sign in again"));
        assert!(matches!(click.as_slice(), [Message::Account(Action::Start("xai-oauth"))]));

        // A current token hides the recovery controls again and leaves other providers alone.
        store(json!({ id: {"access_token": "current", "expires_at": chrono::Utc::now().timestamp() + 3600} }));
        assert!(status(&app, provider).logged_in);
        let labels = element_texts(super::super::view(&app));
        assert!(!labels.iter().any(|line| line == tr("Sign in again")), "{labels:?}");
        assert!(!status(&app, accounts::provider("minimax-oauth").unwrap()).logged_in);
    });
}
