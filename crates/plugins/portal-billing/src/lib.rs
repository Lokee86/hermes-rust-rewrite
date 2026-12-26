//! Optional Portal billing summary and free-tier offer for the account pages. The host fetches the
//! reply and owns sign-in; this crate only reads it. There is nothing here that can spend money.
use serde_json::Value;

/// Shown once to someone who has not signed in.
pub const OFFER: &str = "Free Nous inference is now available. Sign in with a Nous account to unlock more models and tools.";

/// What one billing reply says. A failure to answer never reads as an empty balance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overview {
    /// Labels and values in display order.
    Details(Vec<(&'static str, String)>),
    /// The account answered with nothing this role may see.
    Empty,
    /// The account or role has no billing access.
    Ineligible,
    /// Portal refused the sign-in itself.
    SignInAgain,
    Unavailable,
}

const FIELDS: [(&str, &str); 8] = [
    ("Organization", "/org/name"),
    ("Role", "/org/role"),
    ("Credit balance (USD)", "/balanceUsd"),
    ("Monthly spending cap (USD)", "/monthlyCap/limitUsd"),
    ("Auto-reload", "/autoReload/enabled"),
    ("Reload threshold (USD)", "/autoReload/thresholdUsd"),
    ("Reload to (USD)", "/autoReload/reloadToUsd"),
    ("Keep going on credits", "/keepGoingOnCredits/enabled"),
];

/// Read the reply to `GET /api/billing/state`.
pub fn overview(status: u16, body: &[u8]) -> Overview {
    match status {
        200..=299 => details(body),
        401 => Overview::SignInAgain,
        403 => Overview::Ineligible,
        _ => Overview::Unavailable,
    }
}

fn details(body: &[u8]) -> Overview {
    let Ok(data @ Value::Object(_)) = serde_json::from_slice::<Value>(body) else {
        return Overview::Unavailable;
    };
    let rows: Vec<_> = FIELDS
        .iter()
        .filter_map(|(label, path)| Some((*label, shown(data.pointer(path)?)?)))
        .chain(card(&data).map(|card| ("Payment method", card)))
        .collect();
    if rows.is_empty() {
        Overview::Empty
    } else {
        Overview::Details(rows)
    }
}

fn shown(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.chars().take(120).collect()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(on) => Some(if *on { "On" } else { "Off" }.into()),
        _ => None,
    }
}

/// Brand and last four digits, only when they are exactly that.
fn card(data: &Value) -> Option<String> {
    let last = data.pointer("/card/last4")?.as_str()?;
    if last.len() != 4 || !last.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let brand = data.pointer("/card/brand").and_then(Value::as_str);
    let brand: String = brand.unwrap_or("Card").chars().take(30).collect();
    Some(format!("{brand} •••• {last}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(status: u16, body: Value) -> Overview {
        overview(status, body.to_string().as_bytes())
    }

    #[test]
    fn a_balance_an_outage_and_an_ineligible_account_stay_distinct() {
        let account = json!({"org":{"name":"Fixture","role":"OWNER"},"balanceUsd":"12.50",
            "monthlyCap":{"limitUsd":40},"autoReload":{"enabled":false,"thresholdUsd":null},
            "keepGoingOnCredits":{"enabled":true},"card":{"brand":"Visa","last4":"4242"}});
        let expected = [
            ("Organization", "Fixture"),
            ("Role", "OWNER"),
            ("Credit balance (USD)", "12.50"),
            ("Monthly spending cap (USD)", "40"),
            ("Auto-reload", "Off"),
            ("Keep going on credits", "On"),
            ("Payment method", "Visa •••• 4242"),
        ];
        let expected = expected.map(|(label, value)| (label, value.to_owned())).to_vec();
        assert_eq!(read(200, account.clone()), Overview::Details(expected));
        // A zero balance is an answer. A failure is not a zero balance.
        assert_eq!(
            read(200, json!({"balanceUsd":0})),
            Overview::Details(vec![("Credit balance (USD)", "0".into())])
        );
        for status in [302, 404, 429, 500, 503] {
            assert_eq!(read(status, account.clone()), Overview::Unavailable, "{status}");
        }
        assert_eq!(read(403, account.clone()), Overview::Ineligible);
        assert_eq!(read(401, account), Overview::SignInAgain);
        assert_eq!(read(200, json!({})), Overview::Empty);
        for body in [&b"not json"[..], b"[]", b"null", b""] {
            assert_eq!(overview(200, body), Overview::Unavailable);
        }
    }

    #[test]
    fn a_card_shows_only_four_digits_and_long_text_is_cut() {
        for last in ["4242424242424242", "42", "42a2", "٤٢٤٢"] {
            assert_eq!(read(200, json!({"card":{"brand":"Visa","last4":last}})), Overview::Empty, "{last}");
        }
        let long = "x".repeat(500);
        let Overview::Details(rows) = read(200, json!({"org":{"name":long,"role":"  "},"card":{"brand":long,"last4":"0001"}})) else {
            panic!("expected details");
        };
        assert_eq!(rows.iter().map(|(label, _)| *label).collect::<Vec<_>>(), ["Organization", "Payment method"]);
        assert_eq!(rows[0].1.len(), 120);
        assert_eq!(rows[1].1, format!("{} •••• 0001", "x".repeat(30)));
    }
}
