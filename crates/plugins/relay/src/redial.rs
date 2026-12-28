use super::ConnectionFailure;
use std::time::{Duration, Instant};

const FIRST_MS: u64 = 5_000;
const MAX_MS: u64 = 60_000;
const STABLE_AFTER_MS: u64 = 60_000;
const DORMANT_MS: u64 = 1_000;
const TRY_AGAIN_LATER: u16 = 1013;
const MAX_EXPONENT: u32 = 30;

fn sample() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    RandomState::new().build_hasher().finish()
}

pub(super) fn delay_for(window_ms: u64, sample: u64) -> Duration {
    let width = u128::from(window_ms) + 1;
    Duration::from_millis(((u128::from(sample) * width) >> 64) as u64)
}

/// Full-jitter re-dial ladder for unexpected socket closes. The first wait is
/// uniform in `[0, 5s]`; each later rung doubles the window up to 60s. Only a
/// connection that stayed up 60s puts the next drop back on the first rung,
/// and a 1013 close (Try Again Later) skips one rung.
pub(super) struct Redial {
    attempt: u32,
    up: Option<(u64, Instant)>,
}

impl Redial {
    pub(super) fn new() -> Self {
        Self {
            attempt: 0,
            up: None,
        }
    }

    pub(super) fn window_ms(&self) -> u64 {
        let power = 1u64 << self.attempt.min(MAX_EXPONENT);
        FIRST_MS.saturating_mul(power).min(MAX_MS)
    }

    #[cfg(test)]
    pub(super) fn attempt(&self) -> u32 {
        self.attempt
    }

    pub(super) fn next_delay(&mut self) -> Duration {
        let delay = delay_for(self.window_ms(), sample());
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    pub(super) fn connection_up(&mut self, generation: u64, now: Instant) {
        if self.up.is_none_or(|(current, _)| current != generation) {
            self.up = Some((generation, now));
        }
    }

    pub(super) fn connection_down(
        &mut self,
        generation: u64,
        close_code: Option<u16>,
        now: Instant,
    ) {
        if let Some((current, since)) = self.up {
            if current != generation {
                return;
            }
            self.up = None;
            if now.saturating_duration_since(since) >= Duration::from_millis(STABLE_AFTER_MS) {
                self.attempt = 0;
            }
        }
        if close_code == Some(TRY_AGAIN_LATER) {
            self.attempt = self.attempt.saturating_add(1);
        }
    }
}

/// Pacing for one configured Relay connection across owner connect attempts.
/// The first dial is spread across the owner retry window. A failed wake keeps
/// the dormant cadence (1s doubling up to 60s) until a descriptor acknowledges
/// it, and a connection that served a generation uses the full-jitter ladder
/// on later drops.
pub(super) struct Dial {
    redial: Redial,
    served: bool,
    dormant: bool,
    dormant_wait_ms: u64,
    generation: u64,
}

impl Dial {
    pub(super) fn new() -> Self {
        Self {
            redial: Redial::new(),
            served: false,
            dormant: false,
            dormant_wait_ms: DORMANT_MS,
            generation: 0,
        }
    }

    pub(super) fn delay(&mut self, spread: Duration) -> Duration {
        if self.dormant {
            let wait = self.dormant_wait_ms;
            self.dormant_wait_ms = wait.saturating_mul(2).min(MAX_MS);
            Duration::from_millis(wait)
        } else if !self.served {
            spread
        } else {
            self.redial.next_delay()
        }
    }

    pub(super) fn connected(&mut self, now: Instant) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.redial.connection_up(self.generation, now);
        self.dormant = false;
        self.dormant_wait_ms = DORMANT_MS;
        self.generation
    }

    pub(super) fn listened(&mut self) {
        self.served = true;
    }

    #[cfg(test)]
    pub(super) fn window_ms(&self) -> u64 {
        self.redial.window_ms()
    }

    pub(super) fn failed(&mut self, close_code: Option<u16>, now: Instant) {
        if !self.served {
            self.dormant = true;
        }
        self.redial.connection_down(0, close_code, now);
    }

    pub(super) fn finished(
        &mut self,
        generation: u64,
        failure: ConnectionFailure,
        close_code: Option<u16>,
        now: Instant,
    ) {
        if generation != self.generation {
            return;
        }
        self.redial.connection_down(generation, close_code, now);
        if matches!(failure, ConnectionFailure::Stopped) {
            self.dormant = true;
            self.dormant_wait_ms = DORMANT_MS;
        }
    }
}
