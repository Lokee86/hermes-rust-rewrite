use super::*;
use axum::{Json, Router, http::HeaderMap, http::StatusCode, response::IntoResponse, routing::get};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const RESET: i64 = 1_800_000_000;

fn reply(primary: f64, secondary: f64, allowed: bool) -> Value {
    json!({"plan_type":"plus","rate_limit":{"allowed":allowed,"limit_reached":!allowed,
        "primary_window":{"used_percent":primary,"limit_window_seconds":18_000,"reset_at":RESET},
        "secondary_window":{"used_percent":secondary,"limit_window_seconds":604_800,"reset_at":RESET + 500}}})
}

#[test]
fn a_reply_separates_a_limit_from_usage_and_from_no_answer() {
    let open = allowance(&reply(42.4, 7.0, true)).unwrap();
    assert_eq!(open.plan.as_deref(), Some("plus"));
    assert!(!open.limited);
    assert_eq!(open.resets_at(), None, "nothing is full");
    assert_eq!(open.windows, [
        Window { minutes: Some(300), used: 42.4, resets_at: Some(RESET) },
        Window { minutes: Some(10_080), used: 7.0, resets_at: Some(RESET + 500) },
    ]);

    let limited = allowance(&reply(100.0, 100.0, false)).unwrap();
    assert!(limited.limited);
    assert_eq!(limited.resets_at(), Some(RESET + 500), "both windows have to reset");
    assert_eq!(allowance(&reply(130.0, 7.0, false)).unwrap().windows[0].used, 100.0);
    assert_eq!(allowance(&reply(100.0, 7.0, false)).unwrap().resets_at(), Some(RESET));

    // The backend's own answer wins over a full window, which credits can cover.
    assert!(!allowance(&reply(100.0, 7.0, true)).unwrap().limited);
    for (flags, expected) in [
        (json!({"allowed":false}), true),
        (json!({"limit_reached":true}), true),
        (json!({"allowed":true,"limit_reached":true}), true),
        (json!({"allowed":true}), false),
        (json!({"limit_reached":false}), false),
        (json!({}), true),
    ] {
        let mut limits = flags.clone();
        limits["primary_window"] = json!({"used_percent":100});
        let read = allowance(&json!({"rate_limit":limits})).unwrap();
        assert_eq!(read.limited, expected, "{flags}");
        assert_eq!(read.windows, [Window { minutes: None, used: 100.0, resets_at: None }]);
    }
    // A refusal without window detail is still a refusal.
    let bare = allowance(&json!({"rate_limit":{"allowed":false}})).unwrap();
    assert!(bare.limited && bare.windows.is_empty() && bare.resets_at().is_none());

    for missing in [
        json!({}),
        json!({"rate_limit":null,"plan_type":"plus"}),
        json!({"rate_limit":{"allowed":true}}),
        json!({"rate_limit":{"primary_window":{"used_percent":"12"}}}),
        json!({"rate_limit":{"primary_window":{"used_percent":-1}}}),
        json!([]),
    ] {
        assert!(allowance(&missing).is_err(), "{missing}");
    }
}

#[test]
fn a_reset_time_requires_every_full_window_to_report_one() {
    for name in ["primary_window", "secondary_window"] {
        let mut raw = reply(100.0, 100.0, false);
        raw["rate_limit"][name].as_object_mut().unwrap().remove("reset_at");
        let read = allowance(&raw).unwrap();
        assert!(read.limited);
        assert_eq!(read.resets_at(), None, "{name} omitted the reset");
        for invalid in [json!(null), json!(0), json!(-1), json!("later"), json!(i64::MAX)] {
            raw["rate_limit"][name]["reset_at"] = invalid;
            assert_eq!(allowance(&raw).unwrap().resets_at(), None, "{raw}");
        }

        raw["rate_limit"][name]["used_percent"] = json!(99.0);
        let other = if name == "primary_window" { RESET + 500 } else { RESET };
        assert_eq!(allowance(&raw).unwrap().resets_at(), Some(other));
    }
}

#[test]
fn window_and_plan_fields_accept_only_plain_values() {
    let read = window(&json!({"used_percent":0,"limit_window_seconds":59,"reset_at":0})).unwrap();
    assert_eq!(read, Window { minutes: None, used: 0.0, resets_at: None });
    assert_eq!(window(&json!({"used_percent":1,"limit_window_seconds":60})).unwrap().minutes, Some(1));
    assert_eq!(plan(&json!("self_serve_business")).as_deref(), Some("self serve business"));
    let long = "p".repeat(33);
    for name in [json!(""), json!(long), json!("a b"), json!("<b>"), json!(7), Value::Null] {
        assert_eq!(plan(&name), None, "{name}");
    }
    assert!(plan(&json!("p".repeat(32))).is_some());
}

#[test]
fn only_the_saved_chatgpt_sign_in_has_a_plan() {
    assert_eq!(MAX_REPLY, 65_536);
    assert!(applies("https://chatgpt.com/backend-api/codex", ""));
    assert!(!applies("https://chatgpt.com/backend-api/codex", "typed-key"));
    assert!(!applies("https://api.x.ai/v1", ""));
    assert!(!applies("https://api.openai.com/v1", ""));
}

/// Answers `expired` with 401, `busy` with 503 and `large` with too much, and records each bearer.
async fn backend() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = seen.clone();
    let app = Router::new().route("/usage", get(move |headers: HeaderMap| {
        let calls = calls.clone();
        async move {
            let bearer = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_owned();
            calls.lock().unwrap().push(bearer.clone());
            match bearer.as_str() {
                "expired" => StatusCode::UNAUTHORIZED.into_response(),
                "busy" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "throttled" => StatusCode::TOO_MANY_REQUESTS.into_response(),
                "large" => vec![b' '; 65_537].into_response(),
                "broken" => "not json".into_response(),
                _ => Json(reply(10.0, 20.0, true)).into_response(),
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/usage", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

#[tokio::test]
async fn a_rejected_check_renews_the_same_sign_in_once() {
    let (url, seen) = backend().await;
    let managed = |renewed: &'static str, renewals: Arc<AtomicUsize>| {
        RequestCredential::managed("expired".into(), "grant-a".into(), move |failed| Box::pin(async move {
            assert_eq!(failed, "expired");
            renewals.fetch_add(1, Ordering::SeqCst);
            Ok(Some(renewed.to_owned()))
        }))
    };
    let renewals = Arc::new(AtomicUsize::new(0));
    let read = read_from(&url, managed("fresh", renewals.clone())).await.unwrap();
    assert_eq!(read.account, "grant-a", "a renewed token is the same sign-in");
    assert_eq!(read.allowance, allowance(&reply(10.0, 20.0, true)).unwrap());
    assert_eq!(*seen.lock().unwrap(), ["expired", "fresh"]);

    // A renewal that is also refused ends the check. It never tries a third time.
    seen.lock().unwrap().clear();
    let error = read_from(&url, RequestCredential::managed("expired".into(), "grant-a".into(), |_| {
        Box::pin(async { Ok(Some("busy".to_owned())) })
    })).await.unwrap_err();
    assert!(error.to_string().contains("503"), "{error}");
    assert_eq!(*seen.lock().unwrap(), ["expired", "busy"]);
    assert_eq!(renewals.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_rejected_quota_check_never_switches_credentials_silently() {
    let (url, seen) = backend().await;
    let renewals = Arc::new(AtomicUsize::new(0));
    let counter = renewals.clone();
    let credential = RequestCredential::managed("throttled".into(), "grant-a".into(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Some("switched-account".to_owned())) })
    });
    let error = read_from(&url, credential).await.unwrap_err().to_string();
    assert!(error.contains("429"), "{error}");
    assert_eq!(renewals.load(Ordering::SeqCst), 0, "a rejected quota check must not rotate or switch credentials");
    assert_eq!(*seen.lock().unwrap(), ["throttled"]);
}

#[tokio::test]
async fn a_failed_check_is_an_error_that_names_no_token() {
    let (url, seen) = backend().await;
    for (key, reason) in [("expired", "401"), ("busy", "503"), ("large", "too large"), ("broken", "invalid")] {
        let error = read_from(&url, RequestCredential::borrowed(key.into())).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{key}: {error}");
        assert!(!format!("{error:?}").contains(&format!("Bearer {key}")));
    }
    assert_eq!(seen.lock().unwrap().len(), 4, "one request per check");
    let error = read_from("http://127.0.0.1:1/usage", RequestCredential::borrowed("secret-token".into())).await.unwrap_err();
    assert!(error.to_string().contains("could not reach") && !format!("{error:?}").contains("secret-token"));

    let one = read_from(&url, RequestCredential::borrowed("one".into())).await.unwrap();
    let two = read_from(&url, RequestCredential::borrowed("two".into())).await.unwrap();
    assert_ne!(one.account, two.account);
    assert!(!one.account.contains("one"));
}

#[tokio::test]
async fn plan_identity_follows_the_active_cli_account() {
    const CHILD: &str = "MERCURY_TEST_ALLOWANCE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .env("MERCURY_DATA_DIR", root.path().join("data"))
            .env(super::super::UPSTREAM_HOME_ENV, root.path())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .status().unwrap();
        assert!(status.success());
        return;
    }
    assert_eq!(account(), None);
    let auth = super::super::upstream_home().unwrap().join("auth.json");
    let mut output = std::fs::File::create_new(auth).unwrap();
    let mut previous = None;
    for token in ["first", "second"] {
        use std::io::{Seek, Write};
        output.rewind().unwrap();
        output.set_len(0).unwrap();
        let credentials = json!({"providers":{(ACCOUNT):{"access_token":token,"expires_at":super::super::now() + 3600}}});
        output.write_all(credentials.to_string().as_bytes()).unwrap();
        let active = account().unwrap();
        assert_eq!(active, RequestCredential::borrowed(token.into()).identity());
        let notice = TurnLimit::new(&request_credential(ACCOUNT).await.unwrap().identity());
        let wire = serde_json::to_value(&notice).unwrap();
        let received: TurnLimit = serde_json::from_value(wire).unwrap();
        assert!(received.matches(&active));
        if let Some(prior) = previous.replace(received) { assert!(!prior.matches(&active)); }
    }
}
