//! Follow a redirected `session_id` returned on a `prompt.submit` receipt.
use mercury_library::SessionSummary;
use serde_json::Value;

/// Ignore empty redirect fields and ordinary same-session receipts.
pub(super) fn extract_admitted_session<'a>(receipt: &'a Value, current_sid: &str) -> Option<&'a str> {
    [&receipt["routed_session_id"], &receipt["ref"]["session_id"], &receipt["session_id"]]
        .into_iter()
        .filter_map(|id| id.as_str().map(str::trim))
        .find(|id| !id.is_empty())
        .filter(|id| *id != current_sid)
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
