use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[test]
fn capture_returns_a_jpeg_block_instead_of_embedding_bytes_in_text() {
    let bytes = [0xff, 0xd8, 0xff, 0xd9];
    let output = screenshot_result(&bytes);
    assert_eq!(output["structuredContent"], json!({"ok":true,"action":"capture"}));
    assert_eq!(output["content"], json!([{"type":"image","mimeType":"image/jpeg","data":"/9j/2Q=="}]));
}

/// A lease the test drives: `epoch` rises on every change and `human` says who holds control.
struct FakePolicy {
    epoch: AtomicU64,
    human: AtomicBool,
}

impl FakePolicy {
    fn new() -> Arc<Self> {
        Arc::new(Self { epoch: AtomicU64::new(1), human: AtomicBool::new(false) })
    }
    fn takeover(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.human.store(true, Ordering::SeqCst);
    }
    fn release(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.human.store(false, Ordering::SeqCst);
    }
    fn epoch(&self) -> u64 { self.epoch.load(Ordering::SeqCst) }
}

impl Policy for FakePolicy {
    fn agent_epoch(&self, _profile: &Path) -> Option<u64> {
        (!self.human.load(Ordering::SeqCst)).then(|| self.epoch())
    }
}

/// Mimics the core's retirement check: it accepts a stop only while the lease still matches the
/// epoch the retirement was decided under.
struct Fake {
    label: &'static str,
    policy: Arc<FakePolicy>,
    attempts: Mutex<Vec<(String, PathBuf, u64)>>,
    accepted: Mutex<Vec<(String, PathBuf, u64)>>,
    refuse_next: AtomicBool,
}

impl Fake {
    fn new(label: &'static str, policy: &Arc<FakePolicy>) -> Arc<Self> {
        Arc::new(Self {
            label,
            policy: policy.clone(),
            attempts: Mutex::new(Vec::new()),
            accepted: Mutex::new(Vec::new()),
            refuse_next: AtomicBool::new(false),
        })
    }
    fn accepted(&self) -> Vec<(String, PathBuf, u64)> { self.accepted.lock().unwrap().clone() }
    fn attempts(&self) -> Vec<(String, PathBuf, u64)> { self.attempts.lock().unwrap().clone() }
    fn stopped(&self) -> bool { !self.accepted.lock().unwrap().is_empty() }
}

impl Driver for Fake {
    fn stop(&self, profile: &Path, epoch: u64) -> bool {
        self.attempts.lock().unwrap().push((self.label.to_owned(), profile.to_owned(), epoch));
        let current = self.policy.agent_epoch(profile) == Some(epoch);
        let allowed = current && !self.refuse_next.swap(false, Ordering::SeqCst);
        if allowed {
            self.accepted.lock().unwrap().push((self.label.to_owned(), profile.to_owned(), epoch));
        }
        allowed
    }
}

fn at(now: f64) -> (Arc<Mutex<f64>>, Arc<FakePolicy>, Backends) {
    let clock = Arc::new(Mutex::new(now));
    let reading = clock.clone();
    let policy = FakePolicy::new();
    let backends = Backends::at(policy.clone(), move || *reading.lock().unwrap());
    (clock, policy, backends)
}

fn set(clock: &Mutex<f64>, now: f64) { *clock.lock().unwrap() = now; }

#[test]
fn an_unused_screen_is_released_at_its_window_and_the_next_call_starts_a_new_driver() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let first = Fake::new("first", &policy);
    let installed = backends.install("s1", Route::Screen, profile, 60.0, 1, first.clone());
    let cached = backends.install("s1", Route::Screen, profile, 60.0, 1, Fake::new("second", &policy));
    assert!(Arc::ptr_eq(&installed, &cached), "a second install keeps the cached driver");
    set(&clock, 1059.0);
    assert!(backends.sweep().is_empty(), "a second past the window is not due");
    assert!(!first.stopped());
    set(&clock, 1060.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(first.accepted(), vec![("first".to_owned(), PathBuf::from("/profiles/alpha"), 1)]);
    assert!(backends.sweep().is_empty(), "a released session is gone");
    let next = Fake::new("next", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, next.clone());
    set(&clock, 1120.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()], "a new session starts a new window");
    assert!(next.stopped());
}

#[test]
fn a_zero_window_never_releases_a_screen() {
    let (clock, policy, backends) = at(1000.0);
    let driver = Fake::new("forever", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/alpha"), 0.0, 1, driver.clone());
    set(&clock, 1_000_000.0);
    assert!(backends.sweep().is_empty(), "0 means never");
    assert!(!driver.stopped());
}

#[test]
fn each_call_restarts_the_idle_window() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    set(&clock, 1050.0);
    {
        let _call = backends.call("s1", &Route::Screen, profile, 1).expect("live session");
        assert!(!driver.stopped(), "admission is use");
    }
    set(&clock, 1061.0);
    assert!(backends.sweep().is_empty(), "measured from the last call, not the first");
    assert!(!driver.stopped());
    set(&clock, 1110.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), 1)]);
}

#[test]
fn each_profile_keeps_its_own_window() {
    let (clock, policy, backends) = at(1000.0);
    let kept = Fake::new("kept", &policy);
    let gone = Fake::new("gone", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/off"), 0.0, 1, kept.clone());
    backends.install("s1", Route::Screen, Path::new("/profiles/short"), 60.0, 1, gone.clone());
    set(&clock, 4600.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/short".to_owned()]);
    assert!(!kept.stopped(), "the off profile's window never expires");
    assert_eq!(gone.accepted(), vec![("gone".to_owned(), PathBuf::from("/profiles/short"), 1)]);
}

#[test]
fn teardown_runs_under_the_profile_the_session_was_installed_from() {
    let (clock, policy, backends) = at(1000.0);
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/other"), 60.0, 1, driver.clone());
    // Another profile is installed later and is the only one the sweep could confuse it with.
    backends.install("s2", Route::Screen, Path::new("/profiles/main"), 0.0, 1, Fake::new("other", &policy));
    set(&clock, 4600.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/other".to_owned()]);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), PathBuf::from("/profiles/other"), 1)]);
}

#[test]
fn a_call_in_flight_is_retired_once_it_settles_even_when_the_viewer_closed() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, 1).expect("live session");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty(), "an in-flight call is use, not idleness");
    assert!(!driver.stopped(), "never retired mid-call");
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert!(!driver.stopped(), "the call still holds the session");
    drop(call);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), 1)]);
    assert!(backends.sweep().is_empty(), "already retired");
}

#[test]
fn reopening_a_viewer_cancels_a_pending_idle_stop() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, 1).expect("live session");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty(), "the sweep waits for the call");
    assert_eq!(backends.reopen_viewer(profile, "s1"), 1, "a viewer attached");
    drop(call);
    assert!(!driver.stopped(), "reopening the viewer cancelled the pending stop");
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert!(driver.stopped(), "closing the final viewer retires the driver");
}

#[test]
fn a_reopen_cancels_a_final_close_that_was_waiting_for_the_call() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, 1).expect("live session");
    set(&clock, 5000.0);
    assert_eq!(backends.close_viewer(profile, "s1"), 1, "the final close waits for the call");
    assert_eq!(backends.reopen_viewer(profile, "s1"), 1, "a viewer reopens before the call settles");
    drop(call);
    assert!(!driver.stopped(), "the reopen cancelled the deferred retirement");
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert!(driver.stopped(), "the final close after the reopen retires the driver");
}

#[test]
fn the_final_close_is_authoritative_after_several_opens() {
    let (_clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    assert_eq!(backends.reopen_viewer(profile, "s1"), 1);
    assert_eq!(backends.reopen_viewer(profile, "s1"), 1, "the gateway reports every open");
    assert_eq!(backends.close_viewer(profile, "s1"), 1, "and only the final close");
    assert!(driver.stopped(), "one final close is enough");
    assert_eq!(backends.close_viewer(profile, "s1"), 0, "nothing left to close");
}

#[test]
fn a_viewer_before_first_use_keeps_the_driver_until_disconnect_and_idle() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("screen", &policy);
    backends.reopen_viewer(profile, "s1");
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    set(&clock, 1200.0);
    assert!(backends.sweep().is_empty());
    assert!(backends.detach(profile, "s1", false));
    assert!(backends.sweep().is_empty());
    set(&clock, 1260.0);
    assert_eq!(backends.sweep().len(), 1);
    assert!(driver.stopped());
}

#[test]
fn a_queued_close_cannot_retire_a_reopened_screen_or_a_same_named_device() {
    let (_, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let screen = Fake::new("screen", &policy);
    let device = Fake::new("device", &policy);
    backends.install("chat", Route::Device("desk".into()), profile, 60.0, 1, device.clone());
    backends.install("chat#desk", Route::Screen, profile, 60.0, 1, screen.clone());
    assert!(backends.detach(profile, "chat#desk", true));
    backends.reopen_viewer(profile, "chat#desk");
    backends.finish_close(profile, "chat#desk");
    assert!(!screen.stopped());
    backends.close_viewer(profile, "chat#desk");
    assert!(screen.stopped());
    assert!(!device.stopped());
}

#[test]
fn viewer_events_are_scoped_by_profile_and_session() {
    let (clock, policy, backends) = at(1000.0);
    let alpha = Path::new("/profiles/alpha");
    let beta = Path::new("/profiles/beta");
    let on_alpha = Fake::new("alpha", &policy);
    let on_beta = Fake::new("beta", &policy);
    backends.install("s1", Route::Screen, alpha, 60.0, 1, on_alpha.clone());
    backends.install("s1", Route::Screen, beta, 60.0, 1, on_beta.clone());
    assert_eq!(backends.reopen_viewer(alpha, "s1"), 1, "only alpha's s1");
    set(&clock, 5000.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/beta".to_owned()], "beta's viewer never opened");
    assert!(!on_alpha.stopped(), "alpha's viewer holds its own session");
    assert!(on_beta.stopped());
}

#[test]
fn a_user_controlled_device_stays_connected_even_with_a_bot_like_session_name() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let local = Fake::new("local", &policy);
    let remote = Fake::new("remote", &policy);
    // Both names carry punctuation the old session-id heuristic read as a route: `case#12` looks
    // like a device key and `me@example.org` like a profile scope.
    backends.install("case#12", Route::Device("desk".to_owned()), profile, 60.0, 1, remote.clone());
    backends.install("case#12", Route::Screen, profile, 60.0, 1, local.clone());
    assert_eq!(backends.reopen_viewer(profile, "case#12"), 1, "only the screen route has viewers");
    assert_eq!(backends.close_viewer(profile, "case#12"), 1, "the screen route is the one that closes");
    assert!(local.stopped(), "the closed bot screen retires");
    assert!(!remote.stopped(), "closing a viewer never disconnects the user's device");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty(), "the user's device is never idle-retired");
    assert!(!remote.stopped());
    assert_eq!(backends.reopen_viewer(Path::new("/profiles/beta"), "case#12"), 0, "profile is part of the scope");
}

#[test]
fn a_shared_driver_stops_once_when_both_sessions_release_it() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let shared = Fake::new("shared", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, shared.clone());
    backends.install("s2", Route::Screen, profile, 60.0, 1, shared.clone());
    set(&clock, 5000.0);
    let released = backends.sweep();
    assert_eq!(released, vec!["s1@/profiles/alpha".to_owned(), "s2@/profiles/alpha".to_owned()]);
    assert_eq!(shared.accepted().len(), 1, "one driver, one stop, once both sessions released it");
    assert_eq!(shared.accepted(), vec![("shared".to_owned(), profile.to_owned(), 1)]);
}

#[test]
fn a_call_needs_the_installed_session_route_and_profile() {
    let (_clock, _policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    assert!(backends.call("missing", &Route::Screen, profile, 1).is_none());
    backends.install("s1", Route::Screen, profile, 60.0, 1, Fake::new("driver", &FakePolicy::new()));
    assert!(backends.call("s1", &Route::Device("desk".to_owned()), profile, 1).is_none(), "route is part of the key");
    assert!(backends.call("s1", &Route::Screen, Path::new("/profiles/beta"), 1).is_none(), "profile is part of the key");
}

#[test]
fn a_settled_call_inside_the_window_keeps_the_driver() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    set(&clock, 1030.0);
    backends.call("s1", &Route::Screen, profile, 1).expect("live session");
    assert!(!driver.stopped(), "a settled call inside the window keeps the driver");
}

#[test]
fn a_settled_call_past_the_window_retires_the_driver_once_under_its_profile() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, 1).expect("live session");
    set(&clock, 5000.0);
    drop(call);
    assert_eq!(driver.accepted().len(), 1, "the settled call is due and retires under its profile");
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), 1)]);
    assert!(backends.sweep().is_empty());
}

#[test]
fn a_takeover_during_a_call_makes_the_deferred_retirement_stale() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    let admitted = policy.epoch();
    backends.install("s1", Route::Screen, profile, 60.0, admitted, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, admitted).expect("live session");
    set(&clock, 5000.0);
    assert_eq!(backends.close_viewer(profile, "s1"), 1, "the final close waits for the call");
    policy.takeover();
    policy.release();
    drop(call);
    assert!(!driver.stopped(), "a takeover and hand-back while the call ran makes the stop stale");
    assert_eq!(driver.attempts(), vec![("driver".to_owned(), profile.to_owned(), admitted)]);
    // The live session is now bound to the lease the agent holds; the next window retires it.
    set(&clock, 5060.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), policy.epoch())]);
}

#[test]
fn a_refused_retirement_keeps_the_session_live_for_the_next_decision() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    driver.refuse_next.store(true, Ordering::SeqCst);
    set(&clock, 5000.0);
    assert_eq!(backends.close_viewer(profile, "s1"), 1, "a stale retirement leaves the entry live");
    assert!(!driver.stopped(), "the core refused the stop");
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()], "a fresh decision retries the close before idle expiry");
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), 1)]);
}

#[test]
fn a_close_while_a_person_holds_the_screen_waits_for_the_hand_back() {
    let (clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 60.0, 1, driver.clone());
    policy.takeover();
    set(&clock, 5000.0);
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert!(driver.attempts().is_empty(), "a person's screen is never stopped");
    policy.release();
    set(&clock, 5060.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), policy.epoch())], "the fresh decision uses the hand-back epoch");
}

#[test]
fn a_held_final_close_is_retried_without_waiting_for_idle() {
    for idle_limit in [0.0, 60.0] {
        let (_clock, policy, backends) = at(1000.0);
        let profile = Path::new("/profiles/alpha");
        let other_profile = Path::new("/profiles/beta");
        let driver = Fake::new("closed", &policy);
        let other = Fake::new("other", &policy);
        let device = Fake::new("device", &policy);
        backends.install("s1", Route::Screen, profile, idle_limit, 1, driver.clone());
        backends.install("s1", Route::Screen, other_profile, 0.0, 1, other.clone());
        backends.install("s1", Route::Device("desk".into()), profile, idle_limit, 1, device.clone());
        policy.takeover();
        assert_eq!(backends.close_viewer(profile, "s1"), 1);
        assert!(backends.sweep().is_empty(), "the final close waits while a person holds control");
        assert!(driver.attempts().is_empty());
        policy.release();
        assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()], "a final close is independent of the idle window");
        assert_eq!(driver.accepted(), vec![("closed".to_owned(), profile.to_owned(), policy.epoch())]);
        assert!(backends.sweep().is_empty(), "the final close retires only once");
        assert!(other.attempts().is_empty(), "a matching session in another profile stays live");
        assert!(device.attempts().is_empty(), "a final close never retires a user device");
    }
}

#[test]
fn a_final_close_survives_a_call_settling_during_takeover() {
    let (_clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 0.0, 1, driver.clone());
    let call = backends.call("s1", &Route::Screen, profile, 1).unwrap();
    policy.takeover();
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    drop(call);
    assert!(!driver.stopped());
    policy.release();
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), policy.epoch())]);
    assert!(backends.sweep().is_empty());
}

#[test]
fn reopening_a_held_screen_cancels_the_final_close_before_handback() {
    let (_clock, policy, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, profile, 0.0, 1, driver.clone());
    policy.takeover();
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert_eq!(backends.reopen_viewer(profile, "s1"), 1);
    policy.release();
    assert!(backends.sweep().is_empty(), "the reopened viewer cancelled the held close");
    assert!(driver.attempts().is_empty());
    assert_eq!(backends.close_viewer(profile, "s1"), 1);
    assert_eq!(driver.accepted(), vec![("driver".to_owned(), profile.to_owned(), policy.epoch())]);
}

#[test]
fn shutdown_stops_running_screens_but_not_a_held_screen_or_a_device() {
    let (_clock, policy, backends) = at(1000.0);
    let first = Fake::new("first", &policy);
    let held = Fake::new("held", &policy);
    let device = Fake::new("device", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/alpha"), 60.0, 1, first.clone());
    backends.install("s2", Route::Screen, Path::new("/profiles/beta"), 60.0, 1, held.clone());
    backends.install("s3", Route::Device("desk".to_owned()), Path::new("/profiles/gamma"), 60.0, 1, device.clone());
    backends.shutdown();
    assert_eq!(first.accepted(), vec![("first".to_owned(), PathBuf::from("/profiles/alpha"), 1)]);
    assert_eq!(held.accepted(), vec![("held".to_owned(), PathBuf::from("/profiles/beta"), 1)]);
    assert!(device.accepted().is_empty(), "a user device is never stopped by shutdown");
    assert_eq!(backends.reopen_viewer(Path::new("/profiles/alpha"), "s1"), 0, "shutdown dropped the screen entry");
}

#[test]
fn shutdown_leaves_a_screen_a_person_holds() {
    let (_clock, policy, backends) = at(1000.0);
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/alpha"), 60.0, 1, driver.clone());
    policy.takeover();
    backends.shutdown();
    assert!(driver.attempts().is_empty(), "a person holding the screen is left alone");
    assert_eq!(backends.reopen_viewer(Path::new("/profiles/alpha"), "s1"), 1, "its entry stays live");
}

#[test]
fn a_screen_named_like_a_device_still_follows_the_screen_window() {
    let (clock, policy, backends) = at(1000.0);
    let driver = Fake::new("driver", &policy);
    // Punctuation alone never chooses the route: this is a screen session that happens to carry a
    // `#` and a device-looking task name, and it still expires with the screen's window.
    backends.install("desk#7@home", Route::Screen, Path::new("/profiles/alpha"), 60.0, 1, driver.clone());
    set(&clock, 1060.0);
    assert_eq!(backends.sweep(), vec!["desk#7@home@/profiles/alpha".to_owned()]);
    assert!(driver.stopped());
}

#[test]
fn a_device_key_carries_its_task_and_a_screen_key_is_the_session_alone() {
    let device = Route::Device("desk".to_owned());
    assert_eq!(device.scoped("s1"), "s1#desk");
    assert!(device.device());
    let screen = Route::Screen;
    assert_eq!(screen.scoped("s1"), "s1");
    assert!(!screen.device());
}

#[test]
fn a_system_clock_registry_releases_a_due_screen() {
    let policy = FakePolicy::new();
    let backends = Backends::with_policy(policy.clone());
    let driver = Fake::new("driver", &policy);
    backends.install("s1", Route::Screen, Path::new("/profiles/alpha"), 0.05, 1, driver.clone());
    std::thread::sleep(std::time::Duration::from_millis(90));
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert!(driver.stopped());
}

#[test]
fn the_tool_schema_names_the_four_actions_and_closes_the_object() {
    let spec = spec();
    assert_eq!(spec["type"], "function");
    assert_eq!(spec["function"]["name"], TOOL);
    assert_eq!(spec["function"]["parameters"]["additionalProperties"], false);
    assert_eq!(spec["function"]["parameters"]["required"], serde_json::json!(["action"]));
    let actions = spec["function"]["parameters"]["properties"]["action"]["enum"].as_array().unwrap().iter()
        .filter_map(Value::as_str).collect::<Vec<_>>();
    assert_eq!(actions, ["capture", "click", "type", "key"]);
    assert!(!mutates(&json!({"action":"capture"})), "capture only reads the screen");
    for action in ["click", "type", "key"] {
        assert!(mutates(&json!({"action":action})), "{action} changes the screen");
    }
    assert!(mutates(&json!({})), "an unknown action is treated as changing the screen");
}

#[test]
fn the_idle_window_reads_the_profiles_config_with_a_thirty_minute_default() {
    for (config, seconds) in [
        ("", 1800.0),
        ("bot_desktop:\n  idle_stop_minutes: 2\n", 120.0),
        ("bot_desktop:\n  idle_stop_minutes: \"2\"\n", 120.0),
        ("bot_desktop:\n  idle_stop_minutes: \" 2 \"\n", 120.0),
        ("bot_desktop:\n  idle_stop_minutes: 0\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: -2\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: .inf\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: .nan\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: 0.5\n", 30.0),
        ("bot_desktop:\n  idle_stop_minutes: never\n", 1800.0),
        ("bot_desktop: [oops\n", 1800.0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        if !config.is_empty() { std::fs::write(dir.path().join("config.yaml"), config).unwrap(); }
        assert_eq!(idle_stop_seconds(dir.path()), seconds, "config: {config:?}");
    }
    assert_eq!(idle_stop_seconds(Path::new("/no/such/profile")), 1800.0);
}

#[test]
fn point_button_and_named_keys_validate_before_any_screen_is_touched() {
    assert_eq!(point(&json!({"x":0,"y":900})).unwrap(), (0, 900));
    assert_eq!(point(&json!({"x":65535,"y":65535})).unwrap(), (65535, 65535));
    assert!(point(&json!({"x":65536,"y":0})).unwrap_err().to_string().contains("outside the screen"));
    assert!(point(&json!({"x":1})).unwrap_err().to_string().contains("y"));
    assert!(point(&json!({"y":1})).unwrap_err().to_string().contains("x"));
    assert_eq!(button(&json!({})).unwrap(), 1, "left by default");
    assert_eq!(button(&json!({"button":"left"})).unwrap(), 1);
    assert_eq!(button(&json!({"button":"middle"})).unwrap(), 2);
    assert_eq!(button(&json!({"button":"right"})).unwrap(), 4);
    assert!(button(&json!({"button":"fourth"})).unwrap_err().to_string().contains("Unknown mouse button"));
    for (name, code) in [
        ("enter", 0xff0du32), ("tab", 0xff09), ("escape", 0xff1b), ("backspace", 0xff08),
        ("delete", 0xffff), ("up", 0xff52), ("down", 0xff54), ("left", 0xff51),
        ("right", 0xff53), ("home", 0xff50), ("end", 0xff57),
    ] {
        assert_eq!(keycode(name).unwrap(), code, "{name}");
    }
    assert!(keycode("f13").unwrap_err().to_string().contains("Unknown key"));
}

#[test]
fn click_type_and_key_encode_the_rfb_messages() {
    let (x, y, bytes) = click_bytes(&json!({"x":10,"y":20,"button":"right"})).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&rfb::pointer(0, 10, 20));
    expected.extend_from_slice(&rfb::pointer(4, 10, 20));
    expected.extend_from_slice(&rfb::pointer(0, 10, 20));
    assert_eq!((x, y), (10, 20));
    assert_eq!(bytes, expected);

    assert_eq!(keysym('a').unwrap(), 0x61);
    assert_eq!(keysym(' ').unwrap(), 0x20);
    assert_eq!(keysym('~').unwrap(), 0x7e);
    assert_eq!(keysym('\n').unwrap(), 0xff0d);
    assert_eq!(keysym('\t').unwrap(), 0xff09);
    assert!(keysym('é').unwrap_err().to_string().contains("printable ASCII"));
    assert!(keysym('\u{1}').unwrap_err().to_string().contains("printable ASCII"));
    let bytes = type_bytes("ab").unwrap();
    let mut expected = Vec::new();
    for symbol in [0x61u32, 0x62] {
        expected.extend_from_slice(&rfb::key(true, symbol));
        expected.extend_from_slice(&rfb::key(false, symbol));
    }
    assert_eq!(bytes, expected);
    assert!(type_bytes("").unwrap_err().to_string().contains("1 to"));
    assert!(type_bytes(&"a".repeat(1000)).is_ok(), "1000 characters is allowed");
    assert!(type_bytes(&"a".repeat(1001)).unwrap_err().to_string().contains("1 to"));

    let (name, bytes) = key_bytes(&json!({"key":"enter"})).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&rfb::key(true, 0xff0d));
    expected.extend_from_slice(&rfb::key(false, 0xff0d));
    assert_eq!(name, "enter");
    assert_eq!(bytes, expected);
    assert!(key_bytes(&json!({})).unwrap_err().to_string().contains("named key"));
    assert!(key_bytes(&json!({"key":"nope"})).unwrap_err().to_string().contains("Unknown key"));
}

#[test]
fn screen_driver_retires_only_the_current_agent_lease() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let before = LeasePolicy.agent_epoch(profile).unwrap();
    let held = lease::acquire(profile, "viewer-a", "takeover").unwrap();
    assert_eq!(LeasePolicy.agent_epoch(profile), None);
    assert!(!ScreenDriver.stop(profile, before));
    lease::release_observed(profile, "viewer-a", held.epoch, true).unwrap();
    let current = LeasePolicy.agent_epoch(profile).unwrap();
    assert_eq!(current, held.epoch + 1);
    assert!(!ScreenDriver.stop(profile, before));
    assert!(ScreenDriver.stop(profile, current));
    assert_eq!(LeasePolicy.agent_epoch(profile), Some(current + 1));
}

// These tests use the process-wide backend registry. A concurrent stop_all
// can retire another test's session between invoke and viewer_closed.
static SHARED_BACKENDS: Mutex<()> = Mutex::new(());

#[test]
fn the_plugin_registers_the_tool_and_admits_only_under_the_agents_lease() {
    let _guard = SHARED_BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let tool = ComputerUse;
    assert_eq!(tool.name(), "computer_use");
    assert_eq!(tool.spec()["function"]["name"], "computer_use");
    assert!(tool.mutates(&json!({"action":"click"})));
    assert!(!tool.mutates(&json!({"action":"capture"})));

    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let held = lease::acquire(profile, "viewer-a", "take over").unwrap();
    let refused = tool.invoke(&json!({"action":"capture"}), profile, Some("s1")).unwrap_err();
    assert!(format!("{refused:#}").contains("human holds the screen"), "{refused:#}");
    lease::release_observed(profile, "viewer-a", held.epoch, true).unwrap();
    let missing = tool.invoke(&json!({"action":"capture"}), profile, Some("s1")).unwrap_err();
    let text = format!("{missing:#}");
    assert!(text.contains("not running") || text.contains("Linux hosts"), "{text}");
    // Valid input reaches the driver but must never report success on a stopped screen.
    for action in [
        json!({"action":"click", "x":1, "y":2}),
        json!({"action":"type", "text":"hello"}),
        json!({"action":"key", "key":"enter"}),
    ] {
        let failed = tool.invoke(&action, profile, Some("s1")).unwrap_err();
        let reason = failed.to_string();
        assert!(reason.contains("not running") || reason.contains("Linux hosts"), "{reason}");
    }
    let unknown = tool.invoke(&json!({"action":"warp"}), profile, Some("s1")).unwrap_err();
    assert!(unknown.to_string().contains("Unknown computer_use action"));
    assert!(tool.invoke(&json!({"action":"click"}), profile, Some("s1")).is_err(), "click needs x and y");
    assert!(tool.invoke(&json!({"action":"type","text":""}), profile, Some("s1")).is_err());
    assert!(tool.invoke(&json!({"action":"key","key":"f13"}), profile, Some("s1")).is_err());
}

#[test]
fn viewer_events_for_an_unknown_session_find_nothing() {
    let _guard = SHARED_BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(viewer_opened(dir.path(), "never-opened"), 0);
    assert_eq!(viewer_closed(dir.path(), "never-opened"), 0);
    assert!(backends().sweep().iter().all(|key| !key.contains("never-opened")));
}

#[test]
fn a_sessionless_call_installs_under_the_empty_session_and_its_close_retires_it() {
    let _guard = SHARED_BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    assert!(invoke(&json!({"action":"capture"}), profile, None).is_err(), "no screen runs here");
    assert_eq!(viewer_closed(profile, ""), 1, "the empty-session backend belonged to this profile");
    assert_eq!(viewer_closed(profile, ""), 0, "it was retired by the final close");
}

#[test]
fn plugin_callbacks_cancel_a_pending_close_only_for_a_reconnected_viewer() {
    let _guard = SHARED_BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let tool = ComputerUse;
    assert!(tool.viewer_detached(profile, "unknown", true).is_none());
    assert!(tool.invoke(&json!({"action":"capture"}), profile, Some("chat")).is_err());
    assert!(tool.viewer_detached(profile, "chat", false).is_none());
    let pending = tool.viewer_detached(profile, "chat", true).expect("deferred close");
    tool.viewer_opened(profile, "chat");
    pending();
    let close = tool.viewer_detached(profile, "chat", true).expect("reconnect kept the backend");
    close();
    assert!(tool.viewer_detached(profile, "chat", true).is_none());
}

#[test]
fn stop_all_retires_every_cached_screen_and_leaves_a_held_one() {
    let _guard = SHARED_BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    assert!(invoke(&json!({"action":"capture"}), profile, Some("s1")).is_err(), "no screen runs here");
    ComputerUse.shutdown();
    assert_eq!(viewer_closed(profile, "s1"), 0, "stop_all dropped the cached session");
    assert!(invoke(&json!({"action":"capture"}), profile, Some("s2")).is_err(), "no screen runs here");
    let held = lease::acquire(profile, "viewer-a", "take over").unwrap();
    stop_all();
    assert_eq!(viewer_opened(profile, "s2"), 1, "a person's takeover keeps the session live");
    lease::release_observed(profile, "viewer-a", held.epoch, true).unwrap();
    let _ = viewer_closed(profile, "s2");
}
