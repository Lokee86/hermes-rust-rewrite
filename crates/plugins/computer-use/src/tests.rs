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

mod browser {
    use crate::browser::*;
    use crate::page::{self, Exchange, Session};
    use anyhow::{Context, Result, bail};
    use mercury_engine::machine_access::{self, Action as Permission, Scope};
    use mercury_engine::plugin_tools::Tool;
    use crate::vault_fill;
    use serde_json::{Value, json};
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::Duration,
    };

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// The sandbox registry is process-wide, so the fixtures that install a scripted session into it
    /// (and the teardown that revokes every installed profile) run one at a time.
    fn registry_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A scripted DevTools driver: records every command sent and answers each method from a table.
    #[derive(Clone, Default)]
    struct Driver {
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        script: Arc<Mutex<Vec<(&'static str, Value)>>>,
    }

    impl Driver {
        fn with(self, method: &'static str, result: Value) -> Self {
            self.script.lock().unwrap().push((method, result));
            self
        }
        fn methods(&self) -> Vec<String> {
            self.seen.lock().unwrap().iter().map(|(method, _)| method.clone()).collect()
        }
        fn last(&self, method: &str) -> Option<Value> {
            self.seen.lock().unwrap().iter().rev().find(|(name, _)| name == method).map(|(_, params)| params.clone())
        }
        fn exchange(&self) -> Box<dyn Exchange> {
            Box::new(self.clone())
        }
    }

    impl Exchange for Driver {
        fn send(&mut self, method: &str, params: Value) -> Result<Value> {
            self.seen.lock().unwrap().push((method.to_owned(), params));
            let mut script = self.script.lock().unwrap();
            let index = script.iter().position(|(name, _)| *name == method)
                .with_context(|| format!("unscripted {method}"))?;
            Ok(script.remove(index).1)
        }
    }

    fn page_title(title: &str) -> Value {
        json!({"result": {"value": title}})
    }

    fn filled_flag(profile: &Path, secret: &str, otp: Option<&str>) -> vault_fill::Fill {
        let origin = vault_fill::save_login(profile, "https://login.example.test", "agent@example.test", secret, otp).unwrap();
        vault_fill::fill(profile, &origin, 1700000000).unwrap()
    }

    #[test]
    fn the_browser_schema_names_the_four_actions_and_closes_the_object() {
        let schema = spec();
        assert_eq!(schema["function"]["name"], "browser");
        assert_eq!(schema["function"]["parameters"]["additionalProperties"], false);
        assert_eq!(schema["function"]["parameters"]["required"], json!(["action"]));
        assert_eq!(
            schema["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["navigate", "screenshot", "fill_login", "download"])
        );
        let mut properties: Vec<&str> = schema["function"]["parameters"]["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        properties.sort();
        assert_eq!(properties, vec!["action", "origin", "url"]);
    }

    #[test]
    fn each_browser_action_maps_to_its_machine_permission_and_approval() {
        let rows = [
            ("navigate", Op::Navigate, Permission::Read, true),
            ("screenshot", Op::Screenshot, Permission::Watch, false),
            ("fill_login", Op::FillLogin, Permission::VaultUse, true),
            ("download", Op::Download, Permission::Drive, true),
        ];
        let tool = Browser;
        for (name, expected, permission, changes) in rows {
            let args = json!({"action": name});
            assert_eq!(Op::parse(name), Some(expected));
            assert_eq!(expected.name(), name);
            assert_eq!(expected.permission(), permission, "{name}");
            assert_eq!(expected.mutates(), changes, "{name}");
            assert_eq!(mutates(&args), changes, "{name}");
            assert_eq!(tool.access(&args), Some(mercury_engine::plugin_tools::Access { machine: MACHINE.to_owned(), action: permission }), "{name}");
        }
        assert_eq!(Op::parse("browse"), None);
        let unknown = json!({"action": "browse"});
        assert!(!mutates(&unknown));
        assert_eq!(tool.access(&unknown), None);
        assert!(!mutates(&json!({})), "an action is required");
        assert!(!mutates(&json!({"action": 4})));
    }

    #[test]
    fn sandbox_names_are_readable_and_distinct_for_similar_sessions() {
        let one = sandbox_name("chat/one");
        let two = sandbox_name("chat_one");
        assert!(one.starts_with("chat_one-"), "{one}");
        assert!(two.starts_with("chat_one-"), "{two}");
        assert_ne!(one, two, "two session names that sanitize alike keep separate browser profiles");
        assert_eq!(sandbox_name("chat/one"), one);
        assert_eq!(sandbox_name("hello"), "hello-a430d84680aabd0b");
        assert_eq!(sandbox_name(""), "-cbf29ce484222325");
        let long = sandbox_name(&"x".repeat(80));
        assert!(long.starts_with("xxxxxxxxxxxxxxxxxxxxxxxx-"), "{long}");
        assert_eq!(long.len(), 24 + 1 + 16);
        assert_ne!(long, sandbox_name(&"x".repeat(81)));
    }

    #[test]
    fn browser_unattended_defaults_off_and_reads_the_profiles_browser_block() {
        let home = dir();
        let profile = home.path();
        assert!(!unattended(profile));
        assert_eq!(page::setting(profile, "executable"), None);
        std::fs::write(profile.join("config.yaml"), "other:\n  unattended: true\n").unwrap();
        assert!(!unattended(profile), "an unrelated block is not the browser policy");
        std::fs::write(profile.join("config.yaml"), "browser:\n  unattended: true\n  executable: /opt/fixture/browser\n").unwrap();
        assert!(unattended(profile));
        assert_eq!(page::setting(profile, "executable"), Some("/opt/fixture/browser".to_owned()));
        std::fs::write(profile.join("config.yaml"), "browser:\n  unattended: \"true\"\n").unwrap();
        assert!(!unattended(profile), "only a boolean turns the policy on");
        std::fs::write(profile.join("config.yaml"), "browser: [\n").unwrap();
        assert!(!unattended(profile), "an unreadable file leaves the policy off");
    }

    #[test]
    fn a_navigation_reports_origin_and_raw_title_and_the_masks_of_the_fill_it_left() {
        let home = dir();
        let driver = Driver::default()
            .with("Page.navigate", json!({"frameId": "frame-1"}))
            .with("Runtime.evaluate", page_title("Sign in"));
        let mut session = Session::over(driver.exchange(), home.path());
        let (info, masks) = session.navigate("https://Example.test/login?token=abc#fragment", "https://example.test").unwrap();
        assert_eq!(info.origin, "https://example.test");
        assert_eq!(info.title, "Sign in");
        assert!(masks.is_empty(), "no fill was live before the navigation");
        assert_eq!(session.origin(), "https://example.test");
        assert_eq!(driver.methods(), vec!["Page.navigate", "Runtime.evaluate"]);
        assert_eq!(
            driver.last("Page.navigate").unwrap()["url"],
            "https://Example.test/login?token=abc#fragment",
            "the browser is sent the full address"
        );
        assert_eq!(driver.last("Runtime.evaluate").unwrap()["expression"], "document.title");
    }

    #[test]
    fn a_page_script_failure_and_a_missing_screenshot_are_refused() {
        let home = dir();
        let driver = Driver::default()
            .with("Page.navigate", json!({}))
            .with("Runtime.evaluate", json!({"exceptionDetails": {"text": "ReferenceError"}}));
        let mut session = Session::over(driver.exchange(), home.path());
        let error = session.navigate("https://example.test", "https://example.test").unwrap_err().to_string();
        assert!(error.contains("page script failed"), "{error}");
        assert_eq!(session.origin(), "", "a failed navigation leaves the origin where it was");
        let bare = Driver::default().with("Page.captureScreenshot", json!({}));
        let mut session = Session::over(bare.exchange(), home.path());
        let error = session.screenshot().unwrap_err().to_string();
        assert!(error.contains("returned no screenshot"), "{error}");
    }

    #[test]
    fn fill_login_quotes_the_values_and_requires_every_field_to_hold() {
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "pa\"ss\\word", Some("JBSWY3DPEHPK3PXP"));
        let script = page::fill_script(fill.identifier(), fill.secret(), fill.otp());
        assert!(script.contains("set(password, \"pa\\\"ss\\\\word\")"), "the password is JSON-quoted: {script}");
        assert!(script.contains("set(otp, \"324550\")"), "{script}");
        assert!(script.contains("set(identifier, \"agent@example.test\")"), "{script}");
        assert!(script.contains("HTMLInputElement.prototype"), "the native setter is used so frameworks keep the value");
        let driver = Driver::default()
            .with("Runtime.evaluate", json!({"result": {"value": {"password": true, "identifier": true, "otp": true}}}));
        let mut session = Session::over(driver.exchange(), profile);
        assert!(!session.filled());
        assert_eq!(session.fill_login(&script, fill.fields(), fill.masks()).unwrap(), 3);
        assert!(session.filled());
        assert_eq!(driver.last("Runtime.evaluate").unwrap()["expression"], script);
        assert_eq!(driver.last("Runtime.evaluate").unwrap()["returnByValue"], true);
        let no_seed = filled_flag(profile, "hunter2", None);
        let script = page::fill_script(no_seed.identifier(), no_seed.secret(), no_seed.otp());
        assert!(script.contains("otp: true"), "no code means nothing to check: {script}");
    }

    #[test]
    fn fill_login_refuses_a_page_that_did_not_keep_a_field_and_stays_marked_as_filled() {
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "hunter2", None);
        let script = page::fill_script(fill.identifier(), fill.secret(), fill.otp());
        let cases = [
            (json!({"password": false, "identifier": true, "otp": true}), "no password field"),
            (json!({"password": true, "identifier": false, "otp": true}), "no identifier field"),
        ];
        for (reply, expected) in cases {
            let driver = Driver::default().with("Runtime.evaluate", json!({"result": {"value": reply}}));
            let mut session = Session::over(driver.exchange(), profile);
            let error = session.fill_login(&script, 2, fill.masks()).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(session.filled(), "an attempted fill keeps the page marked so nothing later observes it");
        }
        let coded = filled_flag(profile, "hunter2", Some("JBSWY3DPEHPK3PXP"));
        let script = page::fill_script(coded.identifier(), coded.secret(), coded.otp());
        let driver = Driver::default()
            .with("Runtime.evaluate", json!({"result": {"value": {"password": true, "identifier": true, "otp": false}}}));
        let mut session = Session::over(driver.exchange(), profile);
        let error = session.fill_login(&script, 3, coded.masks()).unwrap_err().to_string();
        assert!(error.contains("did not keep the one-time code"), "{error}");
        assert!(session.filled());
        let driver = Driver::default()
            .with("Runtime.evaluate", json!({"result": {"value": {"password": true, "identifier": true, "otp": false}}}));
        let mut session = Session::over(driver.exchange(), profile);
        assert_eq!(session.fill_login(&script, 2, fill.masks()).unwrap(), 2, "a login without a seed checks no code field");
    }

    #[test]
    fn screenshot_is_refused_while_a_filled_login_is_on_the_page() {
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "hunter2 & more", None);
        let script = page::fill_script(fill.identifier(), fill.secret(), fill.otp());
        let driver = Driver::default()
            .with("Runtime.evaluate", json!({"result": {"value": {"password": true, "identifier": true, "otp": true}}}))
            .with("Page.captureScreenshot", json!({"data": "iVBORw0KGgo="}));
        let mut session = Session::over(driver.exchange(), profile);
        session.fill_login(&script, 2, fill.masks()).unwrap();
        let error = session.screenshot().unwrap_err().to_string();
        assert!(error.contains("filled login is on the page"), "{error}");
        assert!(!driver.methods().iter().any(|method| method == "Page.captureScreenshot"), "no capture is sent for a filled page");
        let fresh = Driver::default().with("Page.captureScreenshot", json!({"data": "iVBORw0KGgo="}));
        let mut other = Session::over(fresh.exchange(), profile);
        assert_eq!(other.screenshot().unwrap(), "iVBORw0KGgo=");
        assert_eq!(fresh.last("Page.captureScreenshot").unwrap(), json!({"format": "png"}));
    }

    /// An exchange whose navigation saves a downloaded file into the session's folder.
    struct Downloading {
        folder: PathBuf,
        name: String,
        body: Vec<u8>,
    }

    impl Exchange for Downloading {
        fn send(&mut self, method: &str, params: Value) -> Result<Value> {
            match method {
                "Page.setDownloadBehavior" => {
                    assert_eq!(params["behavior"], "allow");
                    Ok(json!({}))
                }
                "Page.navigate" => {
                    std::fs::write(self.folder.join(&self.name), &self.body)?;
                    Ok(json!({}))
                }
                "Runtime.evaluate" => Ok(json!({"result": {"value": {"password": true, "identifier": true, "otp": false}}})),
                other => bail!("unscripted {other}"),
            }
        }
    }

    #[test]
    fn download_sets_the_sessions_folder_and_returns_the_name_with_the_live_fill_masks() {
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "hunter2", None);
        let script = page::fill_script(fill.identifier(), fill.secret(), fill.otp());
        let root = profile.join("sandbox");
        let downloads = root.join("downloads");
        let exchange = Downloading { folder: downloads.clone(), name: "hunter2-report.txt".into(), body: b"report".to_vec() };
        let mut session = Session::over(Box::new(exchange), &root);
        session.fill_login(&script, 2, fill.masks()).unwrap();
        let (name, bytes, masks) = session.download("https://files.example.test/report", Duration::from_secs(2)).unwrap();
        assert_eq!(name, "hunter2-report.txt", "the session returns the raw name for the caller to mask");
        assert_eq!(bytes, 6);
        assert_eq!(vault_fill::mask(&masks, &name), "[redacted]-report.txt", "the filled value is masked out of the saved name");
        assert!(!session.filled(), "a finished download clears the live fill");
        let plain = Downloading { folder: downloads.clone(), name: "report.txt".into(), body: b"report".to_vec() };
        let mut session = Session::over(Box::new(plain), &root);
        let (name, bytes, masks) = session.download("https://files.example.test/report", Duration::from_secs(2)).unwrap();
        assert_eq!((name.as_str(), bytes), ("report.txt", 6));
        assert!(masks.is_empty());
    }

    #[test]
    fn a_failed_download_keeps_the_live_fill_in_place() {
        struct Refusing;
        impl Exchange for Refusing {
            fn send(&mut self, method: &str, _: Value) -> Result<Value> {
                if method == "Runtime.evaluate" {
                    return Ok(json!({"result": {"value": {"password": true, "identifier": true, "otp": false}}}));
                }
                bail!("{method} refused");
            }
        }
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "hunter2", None);
        let mut session = Session::over(Box::new(Refusing), profile);
        session.fill_login("true", 2, fill.masks()).unwrap();
        assert!(session.download("https://files.example.test/report", Duration::from_secs(1)).is_err());
        assert!(session.filled(), "a failed download leaves the fill live so nothing observes it");
    }

    #[test]
    fn wait_download_ignores_existing_and_partial_files_and_times_out() {
        let home = dir();
        let folder = home.path().join("downloads");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("old.txt"), b"old").unwrap();
        std::fs::write(folder.join("half.crdownload"), b"partial").unwrap();
        let before = page::files_in(&folder).unwrap();
        assert_eq!(before, vec!["old.txt"], "a partial download is not a finished one");
        let writer = folder.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(writer.join("new.bin"), b"12345").unwrap();
        });
        let (name, bytes) = page::wait_download(&folder, &before, Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!((name.as_str(), bytes), ("new.bin", 5));
        let start = std::time::Instant::now();
        let error = page::wait_download(&folder, &page::files_in(&folder).unwrap(), Duration::from_millis(30)).unwrap_err().to_string();
        assert!(error.contains("did not finish a download"), "{error}");
        assert!(start.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn the_devtools_port_and_target_list_come_from_the_sandboxes_own_files() {
        let home = dir();
        let port_file = home.path().join("DevToolsActivePort");
        let writer = port_file.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(&writer, "9222\n/devtools/browser/fixture\n").unwrap();
        });
        let port = page::wait_devtools_port(&port_file, Duration::from_secs(2), || false).unwrap();
        handle.join().unwrap();
        assert_eq!(port, 9222);
        let missing = home.path().join("absent");
        let error = page::wait_devtools_port(&missing, Duration::from_secs(2), || true).unwrap_err().to_string();
        assert!(error.contains("exited before it was ready"), "{error}");
        let error = page::wait_devtools_port(&missing, Duration::from_millis(30), || false).unwrap_err().to_string();
        assert!(error.contains("did not become ready"), "{error}");
    }

    fn serve_once(reply: String) -> (u16, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 512];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = std::io::Read::read(&mut stream, &mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            std::io::Write::write_all(&mut stream, reply.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        (port, handle)
    }

    #[test]
    fn the_page_target_comes_from_the_browsers_target_list() {
        let body = r#"[{"type":"browser","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/x"},{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/1"}]"#;
        let (port, handle) = serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"));
        let url = page::page_websocket(port).unwrap();
        assert_eq!(url, "ws://127.0.0.1:9222/devtools/page/1", "the browser target is not a page");
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /json/list HTTP/1.1\r\n"), "{request}");
        assert!(request.contains(&format!("Host: 127.0.0.1:{port}")));
        for (reply, expected) in [
            ("HTTP/1.1 200 OK\r\n\r\n[{\"type\":\"browser\"}]", "has no page target"),
            ("HTTP/1.1 500 Nope\r\n\r\n{}", "refused its target list"),
            ("HTTP/1.1 200 OK\r\n\r\nnot json", "unreadable target list"),
        ] {
            let (port, _handle) = serve_once(reply.to_owned());
            let error = page::page_websocket(port).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_reply_is_complete_only_when_its_content_length_arrived_and_a_reply_without_one_waits_for_eof() {
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n";
        assert!(!page::reply_complete(b"HTTP/1.1 200"));
        assert!(!page::reply_complete(head.as_bytes()), "a header block with no body yet is not complete");
        assert!(!page::reply_complete(format!("{head}1234").as_bytes()));
        assert!(page::reply_complete(format!("{head}12345").as_bytes()));
        assert!(page::reply_complete(format!("{head}123456").as_bytes()), "more bytes than announced still parse");
        assert!(!page::reply_complete(b"HTTP/1.1 200 OK\r\n\r\nno length yet"));
        assert!(page::reply_complete(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"), "a zero length reply completes at its headers");
    }

    #[test]
    fn the_target_is_unavailable_when_no_browser_can_be_started() {
        let home = dir();
        let profile = home.path();
        std::fs::write(profile.join("config.yaml"), "browser:\n  executable: /nonexistent/fixture-browser\n").unwrap();
        assert_eq!(page::executable(profile), None, "a named executable that is not a file does not fall back");
        let root = profile.join("browser-sandbox").join(sandbox_name("chat-1"));
        let error = page::launch(profile, &root, Duration::from_millis(200)).err().expect("an unavailable target is refused").to_string();
        assert!(error.contains("sandboxed browser target is unavailable"), "{error}");
        assert!(!root.exists(), "an unavailable target starts nothing and creates no sandbox folder");
    }

    #[test]
    fn the_profile_browser_takes_precedence_over_the_machine_setting() {
        let exe = std::env::current_exe().unwrap();
        if std::env::var_os("MERCURY_TEST_BROWSER_CHILD").is_some() {
            let home = dir();
            let profile = home.path();
            assert_eq!(page::executable(profile), Some(exe));
            std::fs::write(profile.join("config.yaml"), "browser:\n  executable: /nonexistent/fixture-browser\n").unwrap();
            assert!(page::executable(profile).is_none());
            return;
        }
        let child = std::process::Command::new(&exe)
            .arg("the_profile_browser_takes_precedence_over_the_machine_setting")
            .env("MERCURY_TEST_BROWSER_CHILD", "1")
            .env("MERCURY_BROWSER", &exe)
            .output()
            .unwrap();
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
    }

    #[test]
    fn the_browser_is_chosen_from_a_named_file_or_an_installed_one() {
        let home = dir();
        let present = home.path().join("fixture-browser");
        std::fs::write(&present, b"").unwrap();
        assert_eq!(page::resolve(Some(present.display().to_string()), || panic!("installed is not consulted")), Some(present.clone()));
        assert_eq!(page::resolve(Some(home.path().join("absent").display().to_string()), || panic!("a named miss never falls back")), None);
        let installed = home.path().join("installed-browser");
        std::fs::write(&installed, b"").unwrap();
        assert_eq!(page::resolve(None, || Some(installed.clone())), Some(installed));
        assert_eq!(page::resolve(None, || None), None);
        let missing = home.path().join("absent").display().to_string();
        assert_eq!(page::find_installed(&[missing.as_str()]), None);
        let candidate = present.display().to_string();
        assert_eq!(page::find_installed(&[candidate.as_str()]), Some(present));
    }

    #[test]
    fn the_path_search_finds_a_platform_named_browser() {
        let home = dir();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let paths = std::env::join_paths([&bin]).unwrap();
        assert_eq!(page::find_on_path(&paths, cfg!(windows)), None, "an empty folder holds no browser");
        let name = if cfg!(windows) { "chromium.exe" } else { "chromium" };
        let browser = bin.join(name);
        std::fs::write(&browser, b"").unwrap();
        assert_eq!(page::find_on_path(&paths, cfg!(windows)), Some(browser.clone()), "the platform's name is found");
        assert_eq!(page::find_on_path(&paths, !cfg!(windows)), None, "the other platform's spelling is not this file");
    }

    #[cfg(unix)]
    #[test]
    fn a_new_profile_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = dir();
        let profile = home.path().join("fresh-profile");
        let scope = Scope::new(MACHINE, "chat-1", Permission::Read);
        machine_access::allow_once(&profile, &scope).unwrap();
        assert_eq!(std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777, 0o700);
    }

    fn unavailable_profile() -> tempfile::TempDir {
        let home = dir();
        std::fs::write(home.path().join("config.yaml"), "browser:\n  executable: /nonexistent/fixture-browser\n").unwrap();
        home
    }

    fn install(profile: &Path, session: &str, driver: &Driver) {
        sessions().lock().unwrap().insert((profile.to_owned(), session.to_owned()), Session::over(driver.exchange(), profile));
    }

    #[test]
    fn invoke_navigate_masks_the_title_with_the_live_fill() {
        let _guard = registry_guard();
        let home = dir();
        let profile = home.path();
        let fill = filled_flag(profile, "hunter2", Some("JBSWY3DPEHPK3PXP"));
        for action in [Permission::Read, Permission::VaultUse] {
            machine_access::allow_session(profile, &Scope::new(MACHINE, "chat-1", action)).unwrap();
        }
        let driver = Driver::default()
            .with("Runtime.evaluate", json!({"result": {"value": {"password": true, "identifier": true, "otp": true}}}))
            .with("Page.navigate", json!({}))
            .with("Runtime.evaluate", page_title("Welcome hunter2"));
        install(profile, "chat-1", &driver);
        let filled_result = invoke(&json!({"action": "fill_login", "origin": "https://login.example.test"}), profile, Some("chat-1")).unwrap();
        assert_eq!(filled_result["filled_fields"], 3);
        assert_eq!(filled_result["identifier_filled"], true);
        assert!(!filled_result.to_string().contains("hunter2"), "{filled_result}");
        assert!(!filled_result.to_string().contains("324550"), "{filled_result}");
        let navigated = invoke(&json!({"action": "navigate", "url": "https://login.example.test/next?token=abc"}), profile, Some("chat-1")).unwrap();
        assert_eq!(navigated["origin"], "https://login.example.test");
        assert_eq!(navigated["title"], "Welcome [redacted]");
        assert!(!navigated.to_string().contains("hunter2"), "{navigated}");
        assert_eq!(driver.last("Page.navigate").unwrap()["url"], "https://login.example.test/next?token=abc");
        let _ = fill;
    }

    #[test]
    fn invoke_download_masks_the_saved_file_name() {
        let _guard = registry_guard();
        let home = dir();
        let profile = home.path();
        let _fill = filled_flag(profile, "hunter2", None);
        for action in [Permission::Drive, Permission::VaultUse] {
            machine_access::allow_session(profile, &Scope::new(MACHINE, "chat-1", action)).unwrap();
        }
        let downloads = profile.join("downloads");
        let exchange = Downloading { folder: downloads, name: "hunter2-report.txt".into(), body: b"report".to_vec() };
        sessions().lock().unwrap().insert((profile.to_owned(), "chat-1".to_owned()), Session::over(Box::new(exchange), profile));
        invoke(&json!({"action": "fill_login", "origin": "https://login.example.test"}), profile, Some("chat-1")).unwrap();
        let download = invoke(&json!({"action": "download", "url": "https://files.example.test/report"}), profile, Some("chat-1")).unwrap();
        assert_eq!(download["file"], "[redacted]-report.txt");
        assert_eq!(download["bytes"], 6);
        assert!(!download.to_string().contains("hunter2"), "{download}");
    }

    #[test]
    fn revoked_admissions_cannot_start_a_waiting_browser_action() {
        let home = unavailable_profile();
        let profile = home.path();
        let scope = Scope::new(MACHINE, "chat-1", Permission::Read);
        machine_access::allow_once(profile, &scope).unwrap();
        let lease = machine_access::admit(profile, &scope).unwrap();
        machine_access::revoke(profile, MACHINE).unwrap();
        let error = with_session(profile, "chat-1", &lease, |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("permission changed"), "{error}");
        assert!(!profile.join("browser-sandbox").exists());
    }

    #[test]
    fn a_call_that_waited_for_the_sandbox_is_refused_after_a_takeover_claimed_meantime() {
        let _guard = registry_guard();
        let home = dir();
        let profile = home.path().to_owned();
        let driver = Driver::default().with("Page.navigate", json!({})).with("Runtime.evaluate", page_title("taken over"));
        install(&profile, "chat-1", &driver);
        machine_access::allow_session(&profile, &Scope::new(MACHINE, "chat-1", Permission::Read)).unwrap();
        let queued = sessions().lock().unwrap();
        let waiting = {
            let profile = profile.clone();
            std::thread::spawn(move || {
                invoke(&json!({"action": "navigate", "url": "https://example.test"}), &profile, Some("chat-1")).map_err(|error| error.to_string())
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while machine_access::view(&profile).unwrap()["leases"].as_u64() == Some(0) {
            assert!(std::time::Instant::now() < deadline, "the queued call never reached its admission");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(machine_access::takeover(&profile, MACHINE, "a-person").unwrap(), 1);
        drop(queued);
        let error = waiting.join().unwrap().unwrap_err();
        assert!(error.contains("changed while waiting for the sandbox"), "{error}");
        assert!(driver.methods().is_empty(), "no page action ran after the takeover: {:?}", driver.methods());
        stop_session(&profile, "chat-1");
    }

    #[test]
    fn invoke_admits_each_call_through_the_machine_broker() {
        let home = unavailable_profile();
        let profile = home.path();
        let error = invoke(&json!({"action": "navigate", "url": "https://example.test"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("No permission for read on sandbox-browser"), "{error}");
        assert!(!profile.join("browser-sandbox").exists(), "a refused call starts no browser");
        let scope = Scope::new(MACHINE, "chat-1", Permission::Read);
        machine_access::allow_once(profile, &scope).unwrap();
        let error = invoke(&json!({"action": "navigate", "url": "https://example.test"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("sandboxed browser target is unavailable"), "{error}");
        assert!(!machine_access::allowed(profile, &scope).unwrap(), "the answered approval was spent on this one call");
        machine_access::allow_session(profile, &scope).unwrap();
        let error = invoke(&json!({"action": "navigate", "url": "https://example.test"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("sandboxed browser target is unavailable"), "{error}");
        assert!(machine_access::allowed(profile, &scope).unwrap(), "a standing grant stays after a refused call");
    }

    #[test]
    fn invoke_refuses_before_the_browser_when_a_person_holds_or_revoked_the_machine() {
        let home = unavailable_profile();
        let profile = home.path();
        let scope = Scope::new(MACHINE, "chat-1", Permission::Watch);
        machine_access::allow_session(profile, &scope).unwrap();
        let held = machine_access::takeover(profile, MACHINE, "viewer-1").unwrap();
        let error = invoke(&json!({"action": "screenshot"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("A person holds control of sandbox-browser"), "{error}");
        machine_access::hand_back(profile, MACHINE, "viewer-1", held).unwrap();
        let error = invoke(&json!({"action": "screenshot"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("sandboxed browser target is unavailable"), "after the hand back the call reaches the target: {error}");
        machine_access::revoke(profile, MACHINE).unwrap();
        let error = invoke(&json!({"action": "screenshot"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("No permission for watch on sandbox-browser"), "{error}");
        machine_access::allow_session(profile, &scope).unwrap();
        machine_access::reconnect(profile, "chat-1").unwrap();
        let error = invoke(&json!({"action": "screenshot"}), profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("No permission for watch on sandbox-browser"), "a reconnect drops the earlier session grant: {error}");
    }

    #[test]
    fn invoke_refuses_a_vault_use_without_permission_and_never_reads_the_login() {
        let home = unavailable_profile();
        let profile = home.path();
        let origin = "https://login.example.test";
        vault_fill::save_login(profile, origin, "agent@example.test", "hunter2", Some("JBSWY3DPEHPK3PXP")).unwrap();
        let args = json!({"action": "fill_login", "origin": origin});
        let error = invoke(&args, profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("No permission for vault-use on sandbox-browser"), "{error}");
        let scope = Scope::new(MACHINE, "chat-1", Permission::VaultUse);
        machine_access::allow_once(profile, &scope).unwrap();
        let error = invoke(&args, profile, Some("chat-1")).unwrap_err().to_string();
        assert!(error.contains("sandboxed browser target is unavailable"), "{error}");
        assert!(!error.contains("hunter2") && !error.contains(origin), "a refusal names no saved value: {error}");
        assert!(!machine_access::allowed(profile, &scope).unwrap());
    }

    #[test]
    fn invoke_needs_a_url_and_a_known_action() {
        let home = unavailable_profile();
        let profile = home.path();
        for action in [Permission::Read, Permission::Drive] {
            machine_access::allow_session(profile, &Scope::new(MACHINE, "", action)).unwrap();
        }
        let error = invoke(&json!({"action": "navigate"}), profile, None).unwrap_err().to_string();
        assert!(error.contains("browser needs a url"), "{error}");
        let error = invoke(&json!({"action": "download", "url": "  "}), profile, None).unwrap_err().to_string();
        assert!(error.contains("browser needs a url"), "{error}");
        let error = invoke(&json!({"action": "navigate", "url": "ftp://host/file"}), profile, None).unwrap_err().to_string();
        assert!(error.contains("http or https"), "{error}");
        let error = invoke(&json!({"action": "browse"}), profile, None).unwrap_err().to_string();
        assert!(error.contains("Unknown browser action"), "{error}");
        let error = invoke(&json!({}), profile, None).unwrap_err().to_string();
        assert!(error.contains("browser needs an action"), "{error}");
    }

    #[test]
    fn the_browser_tool_registers_and_a_final_close_clears_the_sessions_permission() {
        let _guard = registry_guard();
        let home = unavailable_profile();
        let profile = home.path();
        let tool = Browser;
        assert_eq!(tool.name(), "browser");
        assert_eq!(tool.spec(), spec());
        assert!(tool.mutates(&json!({"action": "navigate"})));
        assert!(!tool.mutates(&json!({"action": "screenshot"})));
        assert!(!tool.unattended(profile));
        std::fs::write(profile.join("config.yaml"), "browser:\n  unattended: true\n  executable: /nonexistent/fixture-browser\n").unwrap();
        assert!(tool.unattended(profile));
        let scope = Scope::new(MACHINE, "chat-1", Permission::Drive);
        machine_access::allow_session(profile, &scope).unwrap();
        assert!(machine_access::allowed(profile, &scope).unwrap());
        assert!(tool.viewer_detached(profile, "chat-1", false).is_none(), "a temporary disconnect is not a final close");
        assert!(tool.invoke(&json!({"action":"browse"}), profile, None).is_err());
        let driver = Driver::default();
        install(profile, "chat-1", &driver);
        install(profile, "chat-2", &driver);
        let close = tool.viewer_detached(profile, "chat-1", true).expect("a final close returns cleanup");
        close();
        {
            let active = sessions().lock().unwrap();
            assert!(!active.contains_key(&(profile.to_owned(), "chat-1".to_owned())));
            assert!(active.contains_key(&(profile.to_owned(), "chat-2".to_owned())));
        }
        assert!(!machine_access::allowed(profile, &scope).unwrap(), "the final close reconnects the session and drops its grant");
        let untouched = Scope::new(MACHINE, "chat-2", Permission::Drive);
        machine_access::allow_session(profile, &untouched).unwrap();
        tool.viewer_detached(profile, "chat-1", true).unwrap()();
        assert!(machine_access::allowed(profile, &untouched).unwrap(), "another session keeps its grant");
        tool.shutdown();
    }

    #[test]
    fn browser_shutdown_stops_the_sandboxes_and_closes_the_machines_permissions() {
        let _guard = registry_guard();
        let home = dir();
        let profile = home.path().join("teardown-profile");
        let scope = Scope::new(MACHINE, "chat-1", Permission::Drive);
        let screen = Scope::new("screen", "chat-1", Permission::Watch);
        machine_access::allow_session(&profile, &scope).unwrap();
        machine_access::allow_session(&profile, &screen).unwrap();
        let driver = Driver::default();
        sessions().lock().unwrap().clear();
        sessions().lock().unwrap().insert((profile.clone(), "chat-1".to_owned()), Session::over(driver.exchange(), &profile));
        assert_eq!(sessions().lock().unwrap().len(), 1);
        Browser.shutdown();
        assert!(sessions().lock().unwrap().is_empty(), "every sandbox is stopped");
        assert!(!machine_access::allowed(&profile, &scope).unwrap(), "the sandbox machine's decisions close at teardown");
        assert!(machine_access::allowed(&profile, &screen).unwrap(), "another machine keeps its decisions");
        stop_all();
        assert!(sessions().lock().unwrap().is_empty(), "a second teardown is harmless");
    }

    /// The controlled fixture: a loopback page with a login form and a downloadable file.
    fn fixture_server() -> (u16, Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_server = stop.clone();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_server.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (content_type, disposition, body): (&str, &str, &[u8]) = match path.as_str() {
                    "/login" => ("text/html", "", b"<!doctype html><html><head><title>Sign in</title></head><body><form><input type=\"text\" name=\"username\"><input type=\"password\" name=\"password\"><button type=\"submit\">Sign in</button></form></body></html>"),
                    "/report.txt" => ("text/plain", "Content-Disposition: attachment; filename=report.txt\r\n", b"report"),
                    _ => ("text/plain", "", b"not found"),
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{disposition}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (port, stop, server)
    }

    #[test]
    #[ignore = "set MERCURY_BROWSER to a Chromium or Edge executable"]
    fn a_real_sandbox_browser_navigates_screenshots_fills_a_login_and_downloads() {
        let (port, stop, server) = fixture_server();
        let home = dir();
        let profile = home.path();
        let origin = format!("http://127.0.0.1:{port}");
        vault_fill::save_login(profile, &origin, "agent@example.test", "fixture-secret", None).unwrap();
        for action in [Permission::Read, Permission::Watch, Permission::VaultUse, Permission::Drive] {
            machine_access::allow_session(profile, &Scope::new(MACHINE, "sandbox-test", action)).unwrap();
        }
        let navigate = invoke(&json!({"action": "navigate", "url": format!("{origin}/login")}), profile, Some("sandbox-test")).unwrap();
        assert_eq!(navigate["origin"], origin);
        assert_eq!(navigate["title"], "Sign in");
        let shot = invoke(&json!({"action": "screenshot"}), profile, Some("sandbox-test")).unwrap();
        let data = shot["content"][0]["data"].as_str().unwrap();
        assert_eq!(shot["content"][0]["mimeType"], "image/png");
        assert!(data.starts_with("iVBORw0KGgo"), "a PNG header: {}", &data[..16.min(data.len())]);
        let fill = invoke(&json!({"action": "fill_login"}), profile, Some("sandbox-test")).unwrap();
        assert_eq!(fill["filled_fields"], 2);
        assert_eq!(fill["identifier_filled"], true);
        assert!(!fill.to_string().contains("fixture-secret"));
        let refused = invoke(&json!({"action": "screenshot"}), profile, Some("sandbox-test")).unwrap_err().to_string();
        assert!(refused.contains("filled login is on the page"), "{refused}");
        let download = invoke(&json!({"action": "download", "url": format!("{origin}/report.txt")}), profile, Some("sandbox-test")).unwrap();
        assert_eq!(download["file"], "report.txt");
        assert_eq!(download["bytes"], 6);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        stop_all();
    }
}

mod page_socket {
    use crate::page::{Cdp, Exchange};
    use serde_json::{Value, json};

    /// A loopback WebSocket that behaves like the page target's DevTools socket: an event and a
    /// stale reply precede the answer, a ping is answered, then a browser error and a close.
    fn devtools_server() -> (u16, std::thread::JoinHandle<()>) {
        use tungstenite::{Message, accept};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut socket = accept(stream).unwrap();
            let first: Value = serde_json::from_str(socket.read().unwrap().into_text().unwrap().as_str()).unwrap();
            socket.send(Message::Text(r#"{"method":"Page.loadEventFired","params":{}}"#.into())).unwrap();
            socket.send(Message::Text(r#"{"id":999,"result":{"stale":true}}"#.into())).unwrap();
            let frame = format!(r#"{{"id":{},"result":{{"frameId":"1"}}}}"#, first["id"]);
            socket.send(Message::Text(frame.into())).unwrap();
            assert_eq!(first["id"], 1);
            let second: Value = serde_json::from_str(socket.read().unwrap().into_text().unwrap().as_str()).unwrap();
            assert_eq!(second["id"], 2);
            socket.send(Message::Ping(vec![1, 2, 3].into())).unwrap();
            assert_eq!(socket.read().unwrap(), Message::Pong(vec![1, 2, 3].into()), "a ping is answered with a pong");
            let frame = format!(r#"{{"id":{},"error":{{"message":"nope"}}}}"#, second["id"]);
            socket.send(Message::Text(frame.into())).unwrap();
            socket.send(Message::Close(None)).unwrap();
            let _ = socket.flush();
        });
        (port, server)
    }

    #[test]
    fn the_devtools_socket_skips_events_answers_pings_and_surfaces_browser_errors() {
        let (port, server) = devtools_server();
        let mut cdp = Cdp::connect(&format!("ws://127.0.0.1:{port}")).unwrap();
        let reply = cdp.send("Page.navigate", json!({"url": "https://example.test"})).unwrap();
        assert_eq!(reply["frameId"], "1", "events and stale replies are skipped");
        let error = cdp.send("Runtime.evaluate", json!({"expression": "1"})).unwrap_err().to_string();
        assert!(error.contains("the browser refused Runtime.evaluate: nope"), "{error}");
        let error = cdp.send("Page.navigate", json!({})).unwrap_err().to_string();
        assert!(error.to_lowercase().contains("closed"), "a closed socket ends the call: {error}");
        server.join().unwrap();
    }

    /// A server that answers `/json/list` over HTTP and then speaks DevTools over the page socket.
    fn page_target_server() -> (u16, std::thread::JoinHandle<()>) {
        use tungstenite::{Message, accept};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut http, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 512];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = std::io::Read::read(&mut http, &mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let body = format!(r#"[{{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            std::io::Write::write_all(&mut http, head.as_bytes()).unwrap();
            std::io::Write::write_all(&mut http, body.as_bytes()).unwrap();
            drop(http);
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut socket = accept(stream).unwrap();
            for (method, result) in [
                ("Page.navigate", json!({"frameId":"1"})),
                ("Runtime.evaluate", json!({"result":{"type":"string","value":"Sign in"}})),
            ] {
                let message: Value = serde_json::from_str(socket.read().unwrap().into_text().unwrap().as_str()).unwrap();
                assert_eq!(message["method"], method);
                let frame = json!({"id":message["id"], "result":result});
                socket.send(Message::Text(frame.to_string().into())).unwrap();
            }
            let _ = socket.close(None);
        });
        (port, server)
    }

    #[test]
    fn a_complete_target_without_a_length_survives_timeout_but_not_a_broken_socket() {
        use std::io::{self, ErrorKind, Read};
        struct Fail(ErrorKind);
        impl Read for Fail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(self.0.into())
            }
        }
        let reply = b"HTTP/1.1 200 OK\r\n\r\n[{\"type\":\"page\",\"webSocketDebuggerUrl\":\"ws://test\"}]";
        for kind in [ErrorKind::TimedOut, ErrorKind::WouldBlock] {
            assert_eq!(crate::page::read_target(reply.as_slice().chain(Fail(kind))).unwrap(), "ws://test");
        }
        assert!(crate::page::read_target(reply.as_slice().chain(Fail(ErrorKind::ConnectionReset))).is_err());
    }

    #[test]
    fn page_target_returns_the_evaluated_document_title() {
        use crate::page;
        let (port, server) = page_target_server();
        let root = tempfile::tempdir().unwrap();
        let cdp = Cdp::connect(&page::page_websocket(port).unwrap()).unwrap();
        let mut session = page::Session::over(Box::new(cdp), root.path());
        let (info, _) = session.navigate("https://example.test", "https://example.test").unwrap();
        assert_eq!(info.title, "Sign in");
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn launch_starts_the_configured_browser_and_drives_its_page_target() {
        use crate::page;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let (port, server) = page_target_server();
        let home = tempfile::tempdir().unwrap();
        let profile = home.path();
        let exe = home.path().join("fixture-browser");
        let script = format!(
            "#!/bin/sh\nfor flag in --headless=new --remote-debugging-port=0 --no-first-run --no-default-browser-check --disable-gpu --disable-extensions --disable-background-networking --disable-sync --mute-audio --disable-popup-blocking; do\n  case \" $* \" in *\" $flag \"*) ;; *) exit 3 ;; esac\ndone\ncase \" $* \" in *\" --user-data-dir=\"*) ;; *) exit 4 ;; esac\nfor last; do :; done\n[ \"$last\" = \"about:blank\" ] || exit 5\ndata=\"\"\nfor arg; do case \"$arg\" in --user-data-dir=*) data=\"${{arg#--user-data-dir=}}\" ;; esac; done\necho $$ > \"$data/pid\"\nprintf '%s\\n/devtools/browser/fixture\\n' {port} > \"$data/DevToolsActivePort\"\nexec sleep 30\n"
        );
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(profile.join("config.yaml"), format!("browser:\n  executable: {}\n", exe.display())).unwrap();
        let root = profile.join("browser-sandbox").join("chat-1");
        let mut session = page::launch(profile, &root, Duration::from_secs(5)).unwrap();
        let (info, _masks) = session.navigate("https://example.test", "https://example.test").unwrap();
        assert_eq!(info.title, "Sign in");
        assert_eq!(session.origin(), "https://example.test");
        assert!(root.join("profile").is_dir(), "the browser gets its own user-data directory");
        #[cfg(target_os = "linux")]
        let process = {
            let pid = std::fs::read_to_string(root.join("profile/pid")).unwrap();
            std::path::Path::new("/proc").join(pid.trim())
        };
        #[cfg(target_os = "linux")]
        assert!(process.exists());
        drop(session);
        #[cfg(target_os = "linux")]
        assert!(!process.exists(), "dropping a session must reap its browser");
        server.join().unwrap();
    }
}
