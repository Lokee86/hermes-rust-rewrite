use super::*;
use mercury_engine::accounts::plan_allowance::Allowance;

const RESET: i64 = 1_800_000_000;

fn reading(account: &str, used: f64, limited: bool) -> Reading {
    let window = Window { minutes: Some(300), used, resets_at: Some(RESET) };
    Reading { account: account.into(), allowance: Allowance { plan: Some("plus".into()), windows: vec![window], limited } }
}

fn at(seconds: i64) -> DateTime<Utc> { DateTime::from_timestamp(seconds, 0).unwrap() }

#[test]
fn a_limit_holds_until_the_same_account_is_confirmed_clear() {
    let mut state = State::default();
    let older = state.begin(Some("a")).unwrap();
    assert_eq!(state.begin(Some("a")), None, "one check at a time");
    state.loading = false;
    let newer = state.begin(Some("a")).unwrap();
    state.settle(newer, Ok(reading("a", 100.0, true)), Some("a"));
    // The older check answers last and succeeded before the limit was reached.
    state.settle(older, Ok(reading("a", 99.0, false)), Some("a"));
    assert_eq!(state.reading, Some(reading("a", 100.0, true)));

    // Neither a new check in progress nor a failed one clears it.
    let failed = state.begin(Some("a")).unwrap();
    assert!(state.loading && state.reading.as_ref().unwrap().allowance.limited);
    state.settle(failed, Err("offline".into()), Some("a"));
    assert!(!state.loading && state.reading.as_ref().unwrap().allowance.limited);
    let shown = lines(&state, true, at(RESET - 1));
    assert!(shown.iter().any(|line| line.starts_with("Limit reached")) && shown.contains(&"offline".to_owned()), "{shown:?}");

    // The asynchronous credential lookup may have read B while A stayed selected.
    let mismatched = state.begin(Some("a")).unwrap();
    state.settle(mismatched, Ok(reading("b", 2.0, false)), Some("a"));
    assert!(!state.loading());
    assert_eq!(state.reading, Some(reading("a", 100.0, true)));

    let confirmed = state.begin(Some("a")).unwrap();
    assert_eq!(state.error, None);
    state.settle(confirmed, Ok(reading("a", 3.0, false)), Some("a"));
    assert!(!lines(&state, true, at(RESET - 1)).iter().any(|line| line.starts_with("Limit reached")));

    // An ordinary reading does not outlive a failed check, which must not look like an empty plan.
    let failed = state.begin(Some("a")).unwrap();
    state.settle(failed, Err("offline".into()), Some("a"));
    assert_eq!(state.reading, None);
    assert_eq!(lines(&state, true, at(0)), ["Unavailable. The remaining allowance is unknown.", "offline"]);
}

#[test]
fn a_reading_never_follows_a_change_of_account_or_provider() {
    let mut state = State::default();
    let first = state.begin(Some("a")).unwrap();
    state.settle(first, Ok(reading("a", 100.0, true)), Some("b"));
    assert!(!state.loading && state.reading.is_none(), "signed in to another account meanwhile");
    let second = state.begin(Some("b")).unwrap();
    state.settle(second, Ok(reading("b", 100.0, true)), None);
    assert!(!state.loading && state.reading.is_none(), "moved to a provider without a plan");

    let third = state.begin(Some("b")).unwrap();
    state.settle(third, Ok(reading("b", 100.0, true)), Some("b"));
    assert!(state.reading.is_some());
    let fourth = state.begin(Some("b")).unwrap();
    state.settle(fourth, Err("offline".into()), Some("c"));
    assert_eq!(state.reading, None, "a failed check does not carry the limit to another account");
    let fifth = state.begin(Some("c")).unwrap();
    state.settle(fifth, Ok(reading("c", 100.0, true)), Some("c"));
    state.begin(Some("d")).unwrap();
    assert_eq!(state.reading, None, "the previous account's limit goes when the next one is checked");
    assert_eq!(State::default().begin(None), None, "nobody is signed in");
}

#[test]
fn signing_out_or_switching_drops_the_reading_error_and_running_check() {
    let limited = || {
        let mut state = State::default();
        let check = state.begin(Some("a")).unwrap();
        state.settle(check, Ok(reading("a", 100.0, true)), Some("a"));
        assert!(state.limited() && state.plan() == "plus");
        state
    };
    let unknown = ["Unavailable. The remaining allowance is unknown."];

    let mut state = limited();
    assert_eq!(state.begin(None), None);
    assert!(!state.limited() && state.plan().is_empty());
    assert_eq!(lines(&state, true, at(0)), unknown, "signed out");

    // The account changes while a refresh for the old one is still running.
    for late in [Ok(reading("a", 100.0, true)), Err("offline".to_owned())] {
        let mut state = limited();
        let old = state.begin(Some("a")).unwrap();
        let new = state.begin(Some("b")).expect("the new account does not wait for the old check");
        assert!(state.loading && !state.limited() && lines(&state, true, at(0)).is_empty());
        state.settle(old, late.clone(), Some("b"));
        assert!(state.loading && state.reading.is_none() && state.error.is_none(), "the late answer is ignored");
        state.settle(new, Ok(reading("b", 3.0, false)), Some("b"));
        assert_eq!(state.reading, Some(reading("b", 3.0, false)));

        // The same change, noticed only when the old answer arrives.
        let mut state = limited();
        let old = state.begin(Some("a")).unwrap();
        state.settle(old, late, Some("b"));
        assert!(!state.loading && !state.limited());
        assert_eq!(lines(&state, true, at(0)), unknown, "no error of the old account either");
    }

    let mut state = limited();
    let failed = state.begin(Some("a")).unwrap();
    state.settle(failed, Err("offline".into()), Some("a"));
    assert!(state.limited(), "the same account keeps its warning");
}

#[test]
fn one_elapsed_window_does_not_mean_all_limits_have_reset() {
    let mut state = State::default();
    let old = state.begin(Some("a")).unwrap();
    let current = state.begin(Some("b")).unwrap();
    let mut limited = reading("b", 100.0, true);
    limited.allowance.windows.push(Window { minutes: Some(10_080), used: 100.0, resets_at: None });
    state.settle(current, Ok(limited.clone()), Some("b"));
    state.settle(old, Ok(reading("a", 2.0, false)), Some("b"));

    let shown = lines(&state, true, at(RESET + 1));
    assert_eq!(shown, [
        format!("5-hour limit: 100% used, resets {}", moment(RESET).unwrap()),
        "Weekly limit: 100% used".into(),
        "Limit reached. Reset time unavailable. Refresh to check again.".into(),
    ]);

    limited.allowance.windows[1].resets_at = Some(RESET + 500);
    let check = state.begin(Some("b")).unwrap();
    state.settle(check, Ok(limited), Some("b"));
    assert!(lines(&state, true, at(RESET + 1)).last().unwrap().contains("until it resets"));
    assert!(lines(&state, true, at(RESET + 500)).last().unwrap().contains("Refresh to confirm"));
    assert!(state.limited());
}

#[test]
fn each_line_says_what_is_known() {
    let mut state = State::default();
    let line = |minutes, resets_at| window_line(&Window { minutes, used: 41.6, resets_at });
    assert_eq!(line(Some(300), None), "5-hour limit: 42% used");
    assert_eq!(line(Some(10_080), None), "Weekly limit: 42% used");
    assert_eq!(line(Some(43_200), None), "30-day limit: 42% used");
    assert_eq!(line(Some(120), None), "2-hour limit: 42% used");
    assert_eq!(line(Some(90), None), "90-minute limit: 42% used");
    assert_eq!(line(None, None), "Plan limit: 42% used");
    let dated = line(Some(300), Some(RESET));
    assert_eq!(dated, format!("5-hour limit: 42% used, resets {}", moment(RESET).unwrap()));

    // A passed reset time is only a reason to check again.
    assert!(limit_line(Some(RESET), at(RESET - 1)).contains("until it resets"));
    assert!(limit_line(Some(RESET), at(RESET)).contains("Refresh to confirm"));
    assert!(limit_line(None, at(RESET)).contains("Reset time unavailable"));

    state.reading = Some(reading("a", 100.0, true));
    assert_eq!(lines(&state, false, at(0)), ["Unavailable here. This chat uses the sign-in on its own gateway."]);
    state = State { loading: true, ..Default::default() };
    assert!(lines(&state, true, at(0)).is_empty(), "nothing is claimed while the first check runs");
}

#[test]
fn switching_back_rejects_a_late_error_and_formats_the_reset_in_local_time() {
    let mut state = State::default();
    let old = state.begin(Some("a")).unwrap();
    state.begin(Some("b")).unwrap();
    let current = state.begin(Some("a")).unwrap();
    assert_ne!(old, current);
    state.settle(old, Err("stale".into()), Some("a"));
    assert!(state.loading() && state.error.is_none());
    assert_eq!(moment(RESET), Some(at(RESET).with_timezone(&Local).format(tr("%a %b %-d, %H:%M")).to_string()));
    assert_eq!(moment(i64::MAX), None);
}
