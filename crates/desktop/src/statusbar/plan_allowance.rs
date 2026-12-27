//! The ChatGPT plan allowance in the status bar's context popup, kept apart from the context window
//! above it. A limit stays on screen until a later check of the same account shows it has lifted, so
//! a failed check never reads as recovery and never as nothing left.
use crate::i18n::tr;
use chrono::{DateTime, Local, Utc};
use mercury_engine::accounts::plan_allowance::{Reading, TurnLimit, Window};

#[derive(Default)]
pub(crate) struct State {
    request: u64,
    loading: bool,
    turn_limited: bool,
    /// The sign-in everything here belongs to. `None` without a plan on this computer.
    account: Option<String>,
    reading: Option<Reading>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum Action {
    Check,
    Checked(u64, Result<Reading, String>),
}

impl State {
    pub fn loading(&self) -> bool { self.loading }

    pub fn limited(&self) -> bool {
        self.turn_limited || self.reading.as_ref().is_some_and(|reading| reading.allowance.limited)
    }

    /// A turn refusal supersedes any outstanding check. It does not tell us a percentage.
    pub(crate) fn turn_limit(&mut self, limit: TurnLimit, account: Option<&str>) {
        self.follow(account);
        if !account.is_some_and(|id| limit.matches(id)) { return; }
        self.request = self.request.wrapping_add(1);
        self.loading = false;
        self.error = None;
        self.reading.take_if(|reading| !reading.allowance.limited);
        self.turn_limited = true;
    }

    pub fn plan(&self) -> &str {
        self.reading.as_ref().and_then(|reading| reading.allowance.plan.as_deref()).unwrap_or_default()
    }

    /// Start a check for the account signed in now, unless one is running. The number names the check.
    pub fn begin(&mut self, account: Option<&str>) -> Option<u64> {
        self.follow(account);
        if self.loading || account.is_none() { return None; }
        self.error = None;
        self.loading = true;
        self.request = self.request.wrapping_add(1);
        Some(self.request)
    }

    /// Take the answer to the latest check. `account` is the sign-in in use now, or `None` when the
    /// chat has moved to a provider without a plan.
    pub fn settle(&mut self, request: u64, answer: Result<Reading, String>, account: Option<&str>) {
        // The account or provider may have changed while the check ran.
        self.follow(account);
        if request != self.request { return; }
        self.loading = false;
        match answer {
            Ok(reading) if Some(reading.account.as_str()) == account => {
                self.turn_limited = false;
                self.reading = Some(reading);
            }
            Ok(_) => {}
            Err(error) => {
                self.reading.take_if(|reading| !reading.allowance.limited);
                self.error = Some(error);
            }
        }
    }

    /// Drop the reading, error and running check of any other sign-in. A late answer to that check
    /// no longer has a matching number.
    fn follow(&mut self, account: Option<&str>) {
        if self.account.as_deref() == account { return; }
        *self = Self { request: self.request.wrapping_add(1), account: account.map(Into::into), ..Self::default() };
    }
}

/// What is known, one line each. The allowance is read with this computer's sign-in, so a chat on
/// another gateway has none here.
pub(crate) fn lines(state: &State, local: bool, now: DateTime<Utc>) -> Vec<String> {
    if !local { return vec![tr("Unavailable here. This chat uses the sign-in on its own gateway.").into()]; }
    let mut lines = Vec::new();
    match &state.reading {
        Some(Reading { allowance, .. }) => {
            lines.extend(allowance.windows.iter().map(window_line));
            if allowance.limited { lines.push(limit_line(allowance.resets_at(), now)); }
        }
        None if state.turn_limited => lines.push(tr("ChatGPT limited a request. Refresh to check the plan allowance.").into()),
        None if state.loading => {}
        None => lines.push(tr("Unavailable. The remaining allowance is unknown.").into()),
    }
    if let Some(error) = &state.error { lines.push(error.clone()); }
    lines
}

fn window_line(window: &Window) -> String {
    let label = match window.minutes {
        Some(300) => tr("5-hour limit").to_owned(),
        Some(10_080) => tr("Weekly limit").to_owned(),
        Some(minutes) if minutes % 1440 == 0 => crate::tr_format!("{}-day limit", "{} 天上限", "{} 天上限", minutes / 1440),
        Some(minutes) if minutes % 60 == 0 => crate::tr_format!("{}-hour limit", "{} 小时上限", "{} 小時上限", minutes / 60),
        Some(minutes) => crate::tr_format!("{minutes}-minute limit", "{minutes} 分钟上限", "{minutes} 分鐘上限"),
        None => tr("Plan limit").to_owned(),
    };
    let used = window.used;
    match window.resets_at.and_then(moment) {
        Some(at) => crate::tr_format!("{label}: {used:.0}% used, resets {at}", "{label}：已用 {used:.0}%，{at} 重置", "{label}：已用 {used:.0}%，{at} 重設"),
        None => crate::tr_format!("{label}: {used:.0}% used", "{label}：已用 {used:.0}%", "{label}：已用 {used:.0}%"),
    }
}

/// Reaching the reset time is not proof. Only another check clears the limit.
fn limit_line(resets_at: Option<i64>, now: DateTime<Utc>) -> String {
    match resets_at {
        Some(at) if at <= now.timestamp() => tr("Limit reached. Its reset time has passed. Refresh to confirm.").into(),
        Some(_) => tr("Limit reached. ChatGPT refuses new requests until it resets.").into(),
        None => tr("Limit reached. Reset time unavailable. Refresh to check again.").into(),
    }
}

fn moment(at: i64) -> Option<String> {
    Some(DateTime::from_timestamp(at, 0)?.with_timezone(&Local).format(tr("%a %b %-d, %H:%M")).to_string())
}

#[cfg(test)]
mod tests;
