//! Which limit a refused request hit.
//!
//! Providers report limits in structured codes and prose. HTTP 400 and 413 can both
//! signal a byte cap, a token limit or a timed quota. Compact a request that exceeds
//! a size limit and wait for a quota to reset.

use fancy_regex::Regex;
use std::sync::LazyLock;

/// The limit a refusal reports, in the terms its recovery depends on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Limit {
    /// The request body is over a byte cap. Compaction brings it under.
    Bytes,
    /// The request is over a token or context cap. Compaction brings it under.
    Tokens,
    /// A quota the request did not outgrow. Waiting clears it; compaction cannot.
    Throttle,
}

/// Wordings that name the request body itself as the thing too large. `error code: 413` is
/// kept out of the strict list because every proxied 413 carries it whatever the reason.
const PAYLOAD_CAPS: &[&str] = &[
    "request entity too large",
    "payload too large",
    "error code: 413",
    "request_too_large",
    "request exceeds the maximum size",
];

/// Wordings that name a quota rather than a size.
const THROTTLES: &[&str] = &[
    "rate limit",
    "rate_limit",
    "too many requests",
    "throttled",
    "requests per minute",
    "tokens per minute",
    "requests per day",
    "try again in",
    "please retry after",
    "resource exhausted",
    "resource_exhausted",
    "resource-exhausted",
    "resourceexhausted",
    "rate increased too quickly",
    "throttlingexception",
    "too many concurrent requests",
    "servicequotaexceededexception",
    "throttling",
];

/// A byte-size subject with the overflow verb directly after it, so a parameter named in
/// the message ("request size parameter page_size exceeds the maximum of 100") is not the
/// body. A response-scoped subject never matches: a smaller request cannot fix it.
static BYTE_SIZE_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    let count = r"(?:\d+|[1-9][0-9]{0,2}(?:,[0-9]{3})+)";
    Regex::new(&format!(concat!(
        r"(?<!response )\b(?:(?:request ?size|(?:request )?(?:body|payload) size)(?: is)? (?:exceed|too large|too big)",
        r"|request body(?: is)? too large|(?:request )?payload(?: is)? too large",
        r"|\b(?:decoded|request) body exceeds {count} bytes",
        r"|\bthe message size (?:\({count} bytes?\) )?(?:is )?exceeds? {count}(?:\.\d+)?\s*(?:bytes?|[kmg]i?b)\b",
        r"|make sure your payload is below)",
    ), count = count))
    .expect("byte-size subject")
});

/// The verbs that turn a size mention into an exceeded limit.
static OVERFLOW_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"exceed|too large|too big|payload is below").expect("overflow verb"));

/// A limit quoted as a count of tokens rather than of bytes. A bare mention of tokens
/// inside a byte cap ("Reduce images or tokens") is not one.
static TOKEN_CAP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\(tpm\)",
        r"|\b(?:\d[\d,]*[km]?\s*tokens?|tokens?\s*(?:per minute|/min|limit)|too many tokens",
        r"|prompt is too long|context[_ ](?:length|window)(?:_exceeded)?|context size|maximum context",
        r"|input token count)\b",
    ))
    .expect("token cap")
});

/// A maximum quoted for something other than the body, which shrinking cannot fix.
static OTHER_MAX_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"maximum size (?:allowed for\b|of \d+\s+(?!bytes?\b|[kmg]i?b\b))").expect("other maximum")
});

/// A quantity of bytes anywhere in the message. A 413 that names one stays a byte cap even
/// beside quota words, because the proxied status line rides on the rewrapped body.
static BYTES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d+(?:\.\d+)?\s*(?:bytes?|[kmg]i?b)\b").expect("byte quantity"));

/// A count per unit of time is a quota, including abbreviated provider wording.
static TIMED_QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:tokens?|requests?)\s*(?:/\s*|per\s+)(?:seconds?|minutes?|hours?|days?|sec|min|hr|[smhd])\b|\b[tr]p[smhd]\b")
        .expect("timed quota")
});

fn found(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

/// A byte cap the message names outright, ignoring the wrapper every proxied 413 carries.
fn named_outright(text: &str) -> bool {
    PAYLOAD_CAPS
        .iter()
        .any(|cap| *cap != "error code: 413" && text.contains(cap))
}

fn names_payload(text: &str) -> bool {
    !text.contains("response payload") && PAYLOAD_CAPS.iter().any(|cap| text.contains(cap))
}

fn names_throttle(text: &str) -> bool {
    THROTTLES.iter().any(|throttle| text.contains(throttle)) || found(&TIMED_QUOTA, text)
}

/// True when the message reports the request body over a byte-size cap. A field-level
/// length complaint counts only when the request or the bytes are named too.
pub(crate) fn byte_cap(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    if !found(&OVERFLOW_VERB, &text) || found(&TOKEN_CAP, &text) {
        return false;
    }
    if found(&BYTE_SIZE_SUBJECT, &text) {
        return true;
    }
    let content_length = ["content length", "content-length"].iter()
        .any(|subject| text.contains(subject) && !text.contains(&format!("response {subject}")));
    content_length
        && text
            .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .any(|word| matches!(word, "request" | "requestsize" | "byte" | "bytes"))
}

/// Structured size codes carry the same limit information as HTTP 413.
/// Keep the original status on the failure for diagnostics and retry policy.
pub(super) fn classify(status: Option<u16>, message: &str, size_code: bool) -> Option<super::FailureKind> {
    use super::FailureKind;
    let status = if size_code { Some(413) } else { status };
    refused(status, message).map(|limit| match limit {
        Limit::Bytes => FailureKind::BodyTooLarge,
        Limit::Tokens => FailureKind::Overflow,
        Limit::Throttle => FailureKind::RateLimit,
    })
}

/// The limit a refusal reports, or `None` for a message that names no size and no quota.
///
/// A 413 names a size but not which one: bytes stay a byte cap even beside quota words,
/// context wording compacts, a timed quota waits, and an unnamed cap compacts. A 400 carrying
/// the same body wording is the same byte cap, which is why a byte-limited gateway cannot
/// turn a compactable turn into a permanent rejection.
fn refused(status: Option<u16>, message: &str) -> Option<Limit> {
    let text = message.to_ascii_lowercase();
    match status {
        Some(413) if found(&TOKEN_CAP, &text) && !names_throttle(&text) => Some(Limit::Tokens),
        Some(413) if found(&BYTES, &text) => Some(Limit::Bytes),
        Some(413) if found(&TIMED_QUOTA, &text) => Some(Limit::Throttle),
        Some(413) if named_outright(&text) => Some(Limit::Bytes),
        Some(413) if names_throttle(&text) => Some(Limit::Throttle),
        // "Input is too long" can refer to either unit. A stated byte limit wins.
        Some(413) if text.contains("input is too long") => Some(Limit::Tokens),
        Some(413) => Some(Limit::Bytes),
        Some(400) if names_payload(&text) && !found(&TOKEN_CAP, &text) && !found(&OTHER_MAX_SIZE, &text) => Some(Limit::Bytes),
        Some(400) if byte_cap(message) => Some(Limit::Bytes),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_token_quotas_and_response_payloads_do_not_compact_the_prompt() {
        use crate::provider::{FailureKind, ProviderFailure, can_fallback, is_byte_cap, is_overflow, provider_error};
        for (status, message, expected, fallback, bytes) in [
            (413, "Rate limit reached on tokens per minute (TPM). Please retry after 10 seconds.", FailureKind::RateLimit, true, false),
            (413, "Quota exceeded: 6000 tokens/min (TPM)", FailureKind::RateLimit, true, false),
            (413, "Quota exceeded: 6000 tokens / min", FailureKind::RateLimit, true, false),
            (413, "Quota exceeded: 100 tokens/sec", FailureKind::RateLimit, true, false),
            (413, "Quota exceeded: 60 requests/hour", FailureKind::RateLimit, true, false),
            (413, "Quota exceeded: 6000 TPM", FailureKind::RateLimit, true, false),
            (400, "Response payload too large", FailureKind::Rejection, false, false),
            (400, "Response content length exceeds 1048576 bytes", FailureKind::Rejection, false, false),
            (400, "Response content-length exceeds 1048576 bytes", FailureKind::Rejection, false, false),
            (400, "Request content length exceeds 1048576 bytes", FailureKind::BodyTooLarge, false, true),
            (413, "This model's maximum context length is 8192 tokens", FailureKind::Overflow, false, false),
            (413, "This model's maximum context length is 8192 tokens (32768 bytes). However, your prompt resulted in 12000 tokens.", FailureKind::Overflow, false, false),
        ] {
            let error = provider_error(&serde_json::json!({"status":status,"error":{"message":message}}));
            assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, expected, "{message}");
            assert_eq!(can_fallback(&error), fallback, "{message}");
            assert_eq!(is_overflow(&error), Some(matches!(expected, FailureKind::Overflow | FailureKind::BodyTooLarge)), "{message}");
            assert_eq!(is_byte_cap(&error), Some(bytes), "{message}");
        }
        let error = provider_error(&serde_json::json!({"status":413,"error":{
            "message":"Quota exceeded: 6000 tokens/min (TPM)","resets_in_seconds":60
        }}));
        assert!(crate::provider::retry_until(&error).is_some_and(|deadline| deadline > std::time::Instant::now()));
    }

    const OPENCODE_GO: &str = "Upstream request failed: [invalid_request_error] decoded body exceeds 50331648 bytes";
    const HOSTED: &str = "The message size (34021227 bytes) exceeds 30.000MB limit.";
    const FIELD: &str = "tools[0].description content length exceeds maximum allowed";
    const RESPONSE: &str = "response size exceeds the maximum size of 1048576 bytes";

    #[test]
    fn a_gateway_that_names_bytes_makes_an_oversized_body_compact() {
        for message in [
            OPENCODE_GO,
            HOSTED,
            "Decoded body exceeds 50,331,648 bytes",
            "The message size (34,021,227 bytes) exceeds 31,457,280 bytes",
            "Request body too large, must be less than 20MB",
            "Request size exceeds the limit of 33554432",
            "Please make sure your payload is below 26214400 bytes in size",
        ] {
            assert!(byte_cap(message), "{message}");
            assert_eq!(refused(Some(400), message), Some(Limit::Bytes), "{message}");
        }
    }

    #[test]
    fn a_field_length_complaint_is_not_the_request_body() {
        // A parameter list that is too long is a rejected request, not a body to shrink.
        assert!(!byte_cap(FIELD));
        assert_eq!(refused(Some(400), FIELD), None);
        // Nor is a response the request cannot shrink.
        assert!(!byte_cap(RESPONSE));
        assert_eq!(refused(Some(400), RESPONSE), None);
    }

    #[test]
    fn an_explicit_token_cap_stays_a_token_cap() {
        let capped = "Request body too large for gpt-4.1 model. Max size: 8000 tokens.";
        assert!(!byte_cap(capped), "a count of tokens is not a count of bytes");
        assert_eq!(refused(Some(400), capped), None, "the token rules own this status");
        assert_eq!(refused(None, capped), None);
    }

    #[test]
    fn a_413_that_names_a_quota_waits_instead_of_compacting() {
        assert_eq!(refused(Some(413), "Too many requests, slow down"), Some(Limit::Throttle));
        assert_eq!(refused(Some(413), "rate limit reached for this route"), Some(Limit::Throttle));
        // Token wording compacts, which is what an exhausted context needs.
        assert_eq!(refused(Some(413), "Requested 12000 tokens, limit 6000"), Some(Limit::Tokens));
        assert_eq!(refused(Some(413), "This model's maximum context length is 8192 tokens"), Some(Limit::Tokens));
    }

    #[test]
    fn a_413_that_names_bytes_stays_a_byte_cap_beside_quota_words() {
        let rewrapped = "error code: 413 - Request too large: 11500000 bytes over the 10MB cap";
        assert_eq!(refused(Some(413), rewrapped), Some(Limit::Bytes));
        assert_eq!(refused(Some(413), "payload too large"), Some(Limit::Bytes));
        // An unnamed 413 still compacts: there is no cheaper recovery to try.
        assert_eq!(refused(Some(413), ""), Some(Limit::Bytes));
    }

    #[test]
    fn payload_wording_and_units_disambiguate_mixed_refusals() {
        use Limit::{Bytes, Throttle, Tokens};
        for (message, expected) in [
            ("Payload too large, please retry after one minute", Bytes),
            ("error code: 413, rate limit reached", Throttle),
            ("error code: 413, rate limit reached at 10 MiB", Bytes),
            ("error code: 413, maximum context length is 8000 tokens", Tokens),
        ] {
            assert_eq!(refused(Some(413), message), Some(expected), "{message}");
        }
        assert_eq!(refused(Some(400), "request_too_large"), Some(Bytes));
        assert_eq!(refused(Some(400), "error code: 413"), Some(Bytes));
        assert_eq!(refused(Some(400), "request_too_large: too many tokens"), None);
        assert_eq!(refused(Some(400), "Request exceeds the maximum size of 5 items"), None);
        assert_eq!(refused(Some(400), "Request exceeds the maximum size of 5 MB"), Some(Bytes));
    }

    #[test]
    fn a_content_length_limit_requires_a_whole_request_or_byte_word() {
        for message in [
            "Request content-length exceeds maximum",
            "Content length exceeds 100 bytes",
            "RequestSize content length too big",
            "Content-length exceeds the byte limit",
        ] {
            assert!(byte_cap(message), "{message}");
        }
        for message in [
            "field_request content length exceeds maximum",
            "request_id content length exceeds maximum",
            "request2 content length exceeds maximum",
            "field content length too big",
            "content length 1024 bytes",
        ] {
            assert!(!byte_cap(message), "{message}");
        }
    }

    #[test]
    fn stream_errors_only_mark_an_actual_body_overflow_as_a_byte_cap() {
        use crate::provider::{is_byte_cap, is_overflow, provider_error};
        for (status, message, compact, bytes) in [
            (None, "Request body too large", true, true),
            (None, "too many tokens", true, false),
            (None, "invalid field", false, false),
            (Some(422), "Request body too large", false, false),
            (Some(413), "rate limit reached", false, false),
            (Some(413), "maximum context length", true, false),
            (Some(400), "payload too large", true, true),
        ] {
            let error = provider_error(&serde_json::json!({"status":status,"error":{"message":message}}));
            assert_eq!(is_overflow(&error), Some(compact), "{message}");
            assert_eq!(is_byte_cap(&error), Some(bytes), "{message}");
        }
        let rate = provider_error(&serde_json::json!({
            "status":413, "error":{"type":"rate_limit_error","message":"payload too large"}
        }));
        assert_eq!(is_overflow(&rate), Some(false));
        assert_eq!(is_byte_cap(&rate), Some(false));
        assert_eq!(is_byte_cap(&anyhow::anyhow!("no provider response")), None);
    }

    #[test]
    fn a_committed_byte_cap_is_not_replayed() {
        let mut error = crate::provider::provider_error(&serde_json::json!({
            "status": 413, "error": {"message": "Request too large: 10 MB"}
        }));
        assert_eq!(crate::provider::is_byte_cap(&error), Some(true));
        assert_eq!(crate::provider::is_overflow(&error), Some(true));
        error.downcast_mut::<crate::provider::ProviderFailure>().unwrap().committed = true;
        assert_eq!(crate::provider::is_byte_cap(&error), Some(false));
        assert_eq!(crate::provider::is_overflow(&error), Some(false));
        assert!(!crate::context::is_overflow(&error));
    }

    #[test]
    fn a_status_this_rule_does_not_own_names_no_limit() {
        for status in [None, Some(401), Some(422), Some(429), Some(500)] {
            assert_eq!(refused(status, OPENCODE_GO), None, "{status:?}");
        }
    }

    #[test]
    fn size_codes_preserve_byte_token_and_quota_recovery() {
        use crate::provider::{is_byte_cap, is_overflow, provider_error};
        for (status, code, message, compact, bytes) in [
            (Some(400), "request_too_large", "Request too large", true, true),
            (Some(400), "payload_too_large", "", true, true),
            (Some(400), "content_too_large", "Bad request", true, true),
            (None, "REQUEST_TOO_LARGE", "Request too large", true, true),
            (None, "request_too_large", "Decoded body exceeds 50331648 bytes. Please retry after 10 seconds.", true, true),
            (Some(400), "request_too_large", "Input is too long (maximum 20 MB)", true, true),
            (Some(413), "request_too_large", "Input is too long", true, false),
            (Some(400), "request_too_large", "Limit of 8192 tokens", true, false),
            (Some(400), "request_too_large", "request_too_large: too many tokens", true, false),
            (Some(400), "payload_too_large", "Payload too large: maximum context length is 8192 tokens", true, false),
            (Some(400), "request_too_large", "request_too_large: 6000 tokens/min", false, false),
            (Some(400), "request_too_large", "Context window exceeded", true, false),
            (None, "request_too_large", "context_length_exceeded", true, false),
            (Some(400), "request_too_large", "Quota of 6000 tokens/min", false, false),
            (Some(413), "payload_too_large", "Maximum context length exceeded", true, false),
            (Some(429), "payload_too_large", "Request too large", false, false),
        ] {
            let error = provider_error(&serde_json::json!({"status":status, "error":{"code":code, "message":message}}));
            assert_eq!(is_overflow(&error), Some(compact), "{code} {message}");
            assert_eq!(is_byte_cap(&error), Some(bytes), "{code} {message}");
        }
        let quota = provider_error(&serde_json::json!({"status":400, "error":{
            "code":"request_too_large", "message":"6000 tokens/min", "resets_in_seconds":60
        }}));
        assert!(crate::provider::can_fallback(&quota));
        assert!(crate::provider::retry_until(&quota).is_some_and(|until| until > std::time::Instant::now()));
    }

    #[tokio::test]
    async fn a_400_that_names_bytes_arrives_as_an_overflow() {
        for error in [
            serde_json::json!({"message":"Request size exceeds the maximum limit of 1048576 bytes"}),
            serde_json::json!({"code":"request_too_large","message":"Request too large"}),
            serde_json::json!({"message":"Request body too large: input is too long (maximum 20 MB)"}),
        ] {
            assert_http_body_limit(error).await;
        }
    }

    async fn assert_http_body_limit(error: serde_json::Value) {
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || async move {
                (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"error":error})))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .json(&serde_json::json!({"model": "fixture"}))
            .send()
            .await
            .unwrap();
        let error = crate::provider::http_error(response, true, crate::provider::ProviderKind::Auto).await;
        assert_eq!(crate::provider::is_overflow(&error), Some(true), "{error:#}");
        assert!(crate::context::is_overflow(&error), "the turn compacts instead of failing");
        assert_eq!(crate::provider::is_byte_cap(&error), Some(true));
        server.abort();
    }
}
