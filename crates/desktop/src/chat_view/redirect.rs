//! Follow a redirected `session_id` returned on a `prompt.submit` receipt.
use mercury_library::SessionSummary;
use serde_json::Value;

pub(super) struct RedirectedSession {
    pub(super) session_id: String,
    pub(super) reason: Option<String>,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Extract the admitted session ID when a gateway hook redirected the send to a
/// different conversation. Returns `None` for ordinary same-session receipts.
pub(super) fn extract_admitted_session(receipt: &Value, current_sid: &str) -> Option<RedirectedSession> {
    let target = receipt["routed_session_id"]
        .as_str()
        .or_else(|| receipt["ref"]["session_id"].as_str())
        .or_else(|| receipt["session_id"].as_str())
        .and_then(|s| non_empty(Some(s)))?;
    if target == current_sid {
        return None;
    }
    let reason = non_empty(receipt["routing_reason"].as_str());
    Some(RedirectedSession { session_id: target, reason })
}

/// Only recycle the source tab when it was an untouched empty draft.
pub(super) fn should_recycle_draft(was_fresh_draft: bool, summary: Option<&SessionSummary>) -> bool {
    was_fresh_draft && summary.is_some_and(crate::tabs::pristine)
}

pub(super) fn redirect_notice(title: &str) -> String {
    let clean = title.trim();
    if !clean.is_empty() && clean != "New chat" {
        crate::i18n::tr_format!("Sent in {clean}", "已发送至 {clean}", "已傳送至 {clean}")
    } else {
        crate::i18n::tr_format!(
            "Message moved to another chat",
            "消息已转至其他对话",
            "訊息已轉至其他對話"
        )
    }
}
