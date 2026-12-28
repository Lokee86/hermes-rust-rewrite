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

enum Field {
    Text,
    Money,
    Switch,
}

const FIELDS: [(&str, &str, Field); 8] = [
    ("Organization", "/org/name", Field::Text),
    ("Role", "/org/role", Field::Text),
    ("Credit balance (USD)", "/balanceUsd", Field::Money),
    ("Monthly spending cap (USD)", "/monthlyCap/limitUsd", Field::Money),
    ("Auto-reload", "/autoReload/enabled", Field::Switch),
    ("Reload threshold (USD)", "/autoReload/thresholdUsd", Field::Money),
    ("Reload to (USD)", "/autoReload/reloadToUsd", Field::Money),
    ("Keep going on credits", "/keepGoingOnCredits/enabled", Field::Switch),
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
    let mut rows = Vec::new();
    for (label, path, field) in FIELDS {
        let Some(value) = data.pointer(path) else { continue };
        match shown(field, value) {
            Ok(Some(value)) => rows.push((label, value)),
            Ok(None) => {}
            Err(()) => return Overview::Unavailable,
        }
    }
    if let Some(card) = card(&data) {
        rows.push(("Payment method", card));
    }
    if rows.is_empty() {
        Overview::Empty
    } else {
        Overview::Details(rows)
    }
}

fn shown(field: Field, value: &Value) -> Result<Option<String>, ()> {
    match (field, value) {
        (_, Value::Null) => Ok(None),
        (Field::Text, Value::String(text)) => {
            Ok((!text.trim().is_empty()).then(|| text.chars().take(120).collect()))
        }
        (Field::Money, Value::Number(number)) => Ok(Some(number.to_string())),
        (Field::Money, Value::String(text)) => {
            let text = text.trim();
            if text.len() > 120 || !decimal(text) {
                return Err(());
            }
            Ok(Some(text.into()))
        }
        (Field::Switch, Value::Bool(on)) => Ok(Some(if *on { "On" } else { "Off" }.into())),
        _ => Err(()),
    }
}

/// Validate decimal strings without rounding them through a floating-point number.
fn decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    (!whole.is_empty() || !fraction.is_empty())
        && whole.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
        && !exponent.is_empty()
        && exponent.bytes().all(|byte| byte.is_ascii_digit())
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

    #[test]
    fn malformed_money_never_looks_like_a_balance_or_spending_limit() {
        let account = json!({
            "balanceUsd": "12.50",
            "monthlyCap": {"limitUsd": "40"},
            "autoReload": {"thresholdUsd": "5", "reloadToUsd": "20"}
        });
        let mut invalid = vec![
            json!(false), json!(true), json!([]), json!({}), json!(""),
            json!(" "), json!("unknown"), json!("NaN"), json!("Infinity"),
            json!("1,234.50"), json!("12 USD"), json!("12.3.4"), json!("1e"),
            json!("1e+"), json!("1eX"), json!("1e2e3"),
        ];
        invalid.push(json!("1".repeat(121)));
        for path in ["/balanceUsd", "/monthlyCap/limitUsd", "/autoReload/thresholdUsd", "/autoReload/reloadToUsd"] {
            for value in &invalid {
                let mut reply = account.clone();
                *reply.pointer_mut(path).unwrap() = value.clone();
                assert_eq!(read(200, reply), Overview::Unavailable, "{path}: {value}");
            }
        }
    }

    #[test]
    fn decimal_money_stays_exact_and_zero_is_still_an_answer() {
        for (value, expected) in [
            (json!("142.5"), "142.5"), (json!(" -0.500 "), "-0.500"),
            (json!("+.5"), "+.5"), (json!("5."), "5."),
            (json!("1E+3"), "1E+3"), (json!("1e-7"), "1e-7"),
            (json!("12345678901234567890.123456789"), "12345678901234567890.123456789"),
            (json!(0), "0"), (json!(12.5), "12.5"), (json!(-5), "-5"),
        ] {
            assert_eq!(
                read(200, json!({"balanceUsd": value})),
                Overview::Details(vec![("Credit balance (USD)", expected.into())])
            );
        }
        let longest = "0".repeat(120);
        assert_eq!(
            read(200, json!({"balanceUsd": longest})),
            Overview::Details(vec![("Credit balance (USD)", longest)])
        );
    }

    #[test]
    fn billing_switches_need_a_boolean_and_absent_values_stay_empty() {
        for key in ["autoReload", "keepGoingOnCredits"] {
            for value in [json!("false"), json!("true"), json!(0), json!(1), json!([]), json!({})] {
                let mut reply = json!({});
                reply[key] = json!({"enabled": value});
                assert_eq!(read(200, reply), Overview::Unavailable, "{key}: {value}");
            }
        }
        assert_eq!(
            read(200, json!({"autoReload": {"enabled": false}, "keepGoingOnCredits": {"enabled": true}})),
            Overview::Details(vec![("Auto-reload", "Off".into()), ("Keep going on credits", "On".into())])
        );
        assert_eq!(
            read(200, json!({"org": {"name": " ", "role": null}, "balanceUsd": null,
                "monthlyCap": {"limitUsd": null}, "autoReload": {"enabled": null},
                "keepGoingOnCredits": null})),
            Overview::Empty
        );
    }


    #[test]
    fn organization_labels_need_text() {
        for org in [json!({"name": true}), json!({"role": 0}), json!({"name": []}), json!({"role": {}})] {
            assert_eq!(read(200, json!({"org": org, "balanceUsd": "0"})), Overview::Unavailable);
        }
    }

}
