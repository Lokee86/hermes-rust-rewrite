use crate::redial::{Dial, Redial, delay_for};
use mercury_gateway_core::messaging::ConnectionFailure;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[test]
fn full_jitter_delays_span_the_whole_window_without_overflow() {
    for (window, sample, millis) in [
        (0u64, 0u64, 0u64),
        (0, u64::MAX, 0),
        (1, 0, 0),
        (1, u64::MAX, 1),
        (3, 1 << 63, 2),
        (5_000, 0, 0),
        (5_000, u64::MAX, 5_000),
        (60_000, 1 << 63, 30_000),
    ] {
        assert_eq!(
            delay_for(window, sample),
            Duration::from_millis(millis),
            "window {window} sample {sample}"
        );
    }
}

#[test]
fn redial_windows_double_up_to_the_ceiling() {
    let mut redial = Redial::new();
    assert_eq!(redial.window_ms(), 5_000);
    assert_eq!(redial.attempt(), 0);
    for (round, window) in [5_000u64, 10_000, 20_000, 40_000, 60_000, 60_000]
        .into_iter()
        .enumerate()
    {
        assert_eq!(redial.window_ms(), window, "round {round}");
        let before = redial.window_ms();
        let delay = redial.next_delay();
        assert!(delay <= Duration::from_millis(before));
        assert_eq!(redial.attempt() as usize, round + 1);
    }
    for _ in 0..40 {
        redial.next_delay();
    }
    assert_eq!(redial.window_ms(), 60_000);
    assert_eq!(redial.attempt(), 46);
}

#[test]
fn drawn_delays_are_bounded_varied_and_nonzero() {
    let mut redial = Redial::new();
    let mut seen = BTreeSet::new();
    for _ in 0..64 {
        let window = redial.window_ms();
        let delay = redial.next_delay();
        assert!(delay <= Duration::from_millis(window));
        seen.insert(delay.as_millis());
    }
    assert!(seen.len() > 1, "delays must vary with the jitter sample");
    assert!(seen.iter().any(|&millis| millis > 0));
}

#[test]
fn a_stable_timed_connection_resets_the_ladder_and_1013_skips_a_rung() {
    let base = Instant::now();
    let mut redial = Redial::new();
    redial.next_delay();
    redial.next_delay();
    assert_eq!(redial.attempt(), 2);
    redial.connection_up(7, base);
    redial.connection_up(7, base + Duration::from_secs(30));
    redial.connection_down(7, None, base + Duration::from_secs(59));
    assert_eq!(redial.attempt(), 2);
    redial.connection_up(7, base);
    redial.connection_down(7, None, base + Duration::from_secs(60));
    assert_eq!(redial.attempt(), 0);
    redial.connection_up(8, base);
    redial.connection_down(8, Some(1013), base + Duration::from_secs(60));
    assert_eq!(redial.attempt(), 1);
    assert_eq!(redial.window_ms(), 10_000);
    for code in [Some(1001), Some(1012), Some(1000), None] {
        let mut plain = Redial::new();
        plain.connection_up(9, base);
        plain.connection_down(9, code, base + Duration::from_secs(60));
        assert_eq!(plain.attempt(), 0, "{code:?}");
        assert_eq!(plain.window_ms(), 5_000);
    }
    let mut early = Redial::new();
    early.connection_down(0, Some(1013), base);
    assert_eq!(early.attempt(), 1);
    assert_eq!(early.window_ms(), 10_000);
}

#[test]
fn a_stale_readers_close_does_not_touch_the_live_connection_or_ladder() {
    let base = Instant::now();
    let mut redial = Redial::new();
    redial.next_delay();
    redial.next_delay();
    assert_eq!(redial.attempt(), 2);
    redial.connection_up(11, base);
    redial.connection_up(12, base);
    redial.connection_down(11, Some(1013), base + Duration::from_secs(120));
    assert_eq!(redial.attempt(), 2);
    assert_eq!(redial.window_ms(), 20_000);
    redial.connection_down(12, None, base + Duration::from_secs(60));
    assert_eq!(redial.attempt(), 0);
    assert_eq!(redial.window_ms(), 5_000);
}

#[test]
fn a_verification_connection_keeps_the_initial_spread() {
    let mut dial = Dial::new();
    let spread = Duration::from_millis(123);
    assert_eq!(dial.delay(spread), spread);
    let _ = dial.connected(Instant::now());
    assert_eq!(dial.delay(spread), spread);
}

#[test]
fn a_failed_wake_retains_the_dormant_cadence_across_retries() {
    let now = Instant::now();
    let spread = Duration::from_millis(200);
    let mut dial = Dial::new();
    assert_eq!(dial.delay(spread), spread);
    dial.failed(None, now);
    for (step, wait) in [1_000u64, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000]
        .into_iter()
        .enumerate()
    {
        assert_eq!(dial.delay(spread), Duration::from_millis(wait), "step {step}");
        if step < 7 {
            dial.failed(None, now);
        }
    }
    let first = dial.connected(now);
    assert_eq!(dial.delay(spread), spread);
    dial.listened();
    let second = dial.connected(now);
    assert_ne!(first, second);
    dial.finished(second, ConnectionFailure::Stopped, None, now);
    assert_eq!(dial.delay(spread), Duration::from_millis(1_000));
    dial.failed(None, now);
    assert_eq!(dial.delay(spread), Duration::from_millis(2_000));
}

#[test]
fn served_connections_use_the_spread_ladder_and_keep_their_rung() {
    let now = Instant::now();
    let spread = Duration::from_millis(200);
    let mut dial = Dial::new();
    dial.listened();
    let generation = dial.connected(now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(1),
    );
    assert_eq!(dial.window_ms(), 5_000);
    dial.failed(None, now);
    assert_eq!(dial.window_ms(), 5_000);
    let _ = dial.delay(spread);
    assert_eq!(dial.window_ms(), 10_000);
    let generation = dial.connected(now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(30),
    );
    assert_eq!(dial.window_ms(), 10_000);
    let generation = dial.connected(now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        Some(1013),
        now + Duration::from_secs(60),
    );
    assert_eq!(dial.window_ms(), 10_000);
    let generation = dial.connected(now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(60),
    );
    assert_eq!(dial.window_ms(), 5_000);
}

#[test]
fn a_late_close_from_an_old_reader_leaves_the_replacement_ladder_alone() {
    let now = Instant::now();
    let spread = Duration::from_millis(200);
    let mut dial = Dial::new();
    dial.listened();
    let old = dial.connected(now);
    let _ = dial.delay(spread);
    let _ = dial.delay(spread);
    let new = dial.connected(now);
    dial.finished(
        old,
        ConnectionFailure::Retryable,
        Some(1013),
        now + Duration::from_secs(120),
    );
    assert_eq!(dial.window_ms(), 20_000);
    dial.finished(
        new,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(60),
    );
    assert_eq!(dial.window_ms(), 5_000);
}

#[test]
fn a_superseded_stop_cannot_put_a_replacement_to_sleep() {
    let now = Instant::now();
    let mut dial = Dial::new();
    let old = dial.connected(now);
    dial.listened();
    let current = dial.connected(now);
    dial.finished(old, ConnectionFailure::Stopped, None, now);
    dial.finished(current, ConnectionFailure::Retryable, None, now);
    dial.delay(Duration::ZERO);
    assert_eq!(dial.window_ms(), 10_000, "the current connection uses the served retry schedule");
    dial.finished(old, ConnectionFailure::Retryable, Some(1013), now);
    assert_eq!(dial.window_ms(), 10_000, "a late overload must not advance the next attempt");
}

#[test]
fn a_successful_handshake_resets_the_dormant_wait() {
    let now = Instant::now();
    let spread = Duration::from_millis(200);
    let mut dial = Dial::new();
    assert_eq!(dial.delay(spread), spread);
    dial.failed(None, now);
    for _ in 0..7 {
        dial.failed(None, now);
        let _ = dial.delay(spread);
    }
    let _ = dial.connected(now);
    dial.failed(None, now);
    assert_eq!(dial.delay(spread), Duration::from_millis(1_000));
}

#[test]
fn a_stopped_connection_resets_the_dormant_wait_and_stays_dormant() {
    let now = Instant::now();
    let spread = Duration::from_millis(200);
    let mut dial = Dial::new();
    let generation = dial.connected(now);
    dial.failed(None, now);
    assert_eq!(dial.delay(spread), Duration::from_millis(1_000));
    dial.finished(generation, ConnectionFailure::Stopped, None, now);
    assert_eq!(dial.delay(spread), Duration::from_millis(1_000));
    assert_eq!(dial.window_ms(), 5_000);
}

#[test]
fn a_failed_dial_keeps_a_pre_handshake_close_code_on_the_ladder() {
    let now = Instant::now();
    let mut dial = Dial::new();
    dial.failed(Some(1013), now);
    dial.listened();
    let generation = dial.connected(now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(1),
    );
    assert_eq!(dial.window_ms(), 10_000);
}

#[test]
fn a_failed_dial_during_a_live_handshake_does_not_touch_it() {
    let now = Instant::now();
    let mut dial = Dial::new();
    dial.listened();
    let generation = dial.connected(now);
    dial.failed(Some(1013), now);
    dial.finished(
        generation,
        ConnectionFailure::Retryable,
        None,
        now + Duration::from_secs(60),
    );
    assert_eq!(dial.window_ms(), 5_000);
}
