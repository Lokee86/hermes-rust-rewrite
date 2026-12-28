//! Pure types and decision helpers for `pre_prompt_submit` and `on_turn_complete`
//! plugin lifecycle hooks. Kept free of gateway imports so the dependency graph stays acyclic.
use mercury_library::SessionSummary;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

pub(super) const MAX_ROUTED_SUBMISSIONS: usize = 2_048;
pub(super) const MAX_CANDIDATE_SESSIONS: usize = 50;
pub(super) const MAX_TITLE_CHARS: usize = 200;
pub(super) const MAX_REPLY_PREVIEW_CHARS: usize = 400;
pub(super) const HOOK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RouteMetadata {
    pub(crate) from_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// Bounded FIFO map of `(origin_session_id, submission_id)` to a hook-redirected
/// target session so retries after a dropped acknowledgement replay idempotently.
#[derive(Default)]
pub(crate) struct RoutedSubmissions {
    order: VecDeque<(String, String)>,
    entries: HashMap<(String, String), (String, RouteMetadata)>,
}

impl RoutedSubmissions {
    pub(crate) fn get(&self, origin: &str, submission_id: &str) -> Option<(String, RouteMetadata)> {
        self.entries.get(&(origin.to_owned(), submission_id.to_owned())).cloned()
    }

    pub(crate) fn insert(
        &mut self,
        origin: String,
        submission_id: String,
        target: String,
        metadata: RouteMetadata,
    ) {
        let key = (origin, submission_id);
        if !self.entries.contains_key(&key) {
            if self.order.len() >= MAX_ROUTED_SUBMISSIONS
                && let Some(oldest) = self.order.pop_front()
            {
                self.entries.remove(&oldest);
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, (target, metadata));
    }
}

pub(super) struct PendingRoutedSubmission {
    pub(super) origin_sid: String,
    pub(super) submission_id: String,
    pub(super) target_sid: String,
    pub(super) metadata: RouteMetadata,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HookAction {
    Continue,
    Block(String),
    Redirect { session_id: String, reason: Option<String> },
    CreateSession { title: String, reason: Option<String> },
}

pub(super) fn sanitize_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "New conversation".into();
    }
    trimmed.chars().take(MAX_TITLE_CHARS).collect()
}

pub(super) fn clean_optional(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(super) fn preview_text(text: &str) -> String {
    text.trim().chars().take(MAX_REPLY_PREVIEW_CHARS).collect()
}

pub(super) fn same_scope(origin: &SessionSummary, target: &SessionSummary) -> bool {
    origin.project_id == target.project_id
        && origin.bot == target.bot
        && origin.roster_audience == target.roster_audience
}

pub(super) fn parse_hook_action(value: &Value) -> HookAction {
    if !value.is_object() {
        return HookAction::Continue;
    }
    if value["action"] == "block" || value["decision"] == "block" {
        let message = value["message"]
            .as_str()
            .or_else(|| value["reason"].as_str())
            .unwrap_or("Blocked by a plugin");
        return HookAction::Block(message.to_owned());
    }
    let reason = clean_optional(value["reason"].as_str());
    if let Some(session_id) = clean_optional(value["session_id"].as_str()) {
        return HookAction::Redirect { session_id, reason };
    }
    if value["create_session"] == true {
        let title = sanitize_title(value["title"].as_str().unwrap_or_default());
        return HookAction::CreateSession { title, reason };
    }
    HookAction::Continue
}

pub(super) fn parse_hook_results(results: Vec<Value>) -> HookAction {
    for result in results {
        let action = parse_hook_action(&result);
        if action != HookAction::Continue {
            return action;
        }
    }
    HookAction::Continue
}

pub(super) fn candidate_entry(row: SessionSummary) -> Value {
    json!({
        "session_id": row.id,
        "title": row.title,
        "updated_at": row.updated_at,
        "last_active": row.last_active,
    })
}

pub(super) fn attach_routing(result: &mut Value, sid: &str, routing: &RouteMetadata) {
    result["routed_session_id"] = json!(sid);
    result["routed_from_session_id"] = json!(routing.from_session_id);
    if let Some(reason) = &routing.reason {
        result["routing_reason"] = json!(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn meta(from: &str, reason: Option<&str>) -> RouteMetadata {
        RouteMetadata { from_session_id: from.into(), reason: reason.map(str::to_owned) }
    }

    fn sample_summary(id: &str, project_id: Option<&str>, bot: Option<&str>) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            title: "Sample".into(),
            project_id: project_id.map(str::to_owned),
            directory: PathBuf::from(format!("/tmp/{id}")),
            created_at: String::new(),
            updated_at: String::new(),
            last_active: None,
            bot: bot.map(str::to_owned),
            member_readable: None,
            roster_audience: None,
            source: mercury_library::SessionSource::Native,
            archived: false,
            hidden: false,
            pinned: false,
            parent_id: None,
        }
    }

    #[test]
    fn parse_hook_action_handles_block_redirect_create_and_passthrough() {
        assert_eq!(parse_hook_results(vec![json!("ignored"), json!(null)]), HookAction::Continue);
        assert_eq!(
            parse_hook_results(vec![json!({"action": "block", "message": "denied"})]),
            HookAction::Block("denied".into()),
        );
        assert_eq!(
            parse_hook_results(vec![json!({"decision": "block", "reason": "policy"})]),
            HookAction::Block("policy".into()),
        );
        assert_eq!(
            parse_hook_results(vec![json!({"session_id": "target-1", "reason": "matched"})]),
            HookAction::Redirect { session_id: "target-1".into(), reason: Some("matched".into()) },
        );
        assert_eq!(
            parse_hook_results(vec![json!({"create_session": true, "title": "  New theme  "})]),
            HookAction::CreateSession { title: "New theme".into(), reason: None },
        );
        assert_eq!(
            parse_hook_results(vec![json!({"create_session": true, "title": "   "})]),
            HookAction::CreateSession { title: "New conversation".into(), reason: None },
        );
    }

    #[test]
    fn routed_submissions_evicts_oldest_entries_at_capacity() {
        let mut cache = RoutedSubmissions::default();
        for i in 0..=MAX_ROUTED_SUBMISSIONS {
            cache.insert("origin".into(), format!("sub-{i}"), format!("target-{i}"), meta("origin", None));
        }
        assert!(cache.get("origin", "sub-0").is_none());
        let latest = cache.get("origin", &format!("sub-{MAX_ROUTED_SUBMISSIONS}")).unwrap();
        assert_eq!(latest.0, format!("target-{MAX_ROUTED_SUBMISSIONS}"));
    }

    #[test]
    fn same_scope_requires_matching_project_and_bot() {
        let base = sample_summary("s1", Some("p1"), None);
        assert!(same_scope(&base, &sample_summary("s2", Some("p1"), None)));
        assert!(!same_scope(&base, &sample_summary("s3", Some("p2"), None)));
        assert!(!same_scope(&base, &sample_summary("s4", Some("p1"), Some("coder"))));
    }

    #[test]
    fn sanitize_title_and_preview_text_bound_length() {
        assert_eq!(sanitize_title("   "), "New conversation");
        assert_eq!(sanitize_title(&"a".repeat(MAX_TITLE_CHARS + 10)).chars().count(), MAX_TITLE_CHARS);
        assert_eq!(
            preview_text(&format!("  {}  ", "b".repeat(MAX_REPLY_PREVIEW_CHARS + 10))).chars().count(),
            MAX_REPLY_PREVIEW_CHARS,
        );
    }

    #[test]
    fn attach_routing_sets_redirect_fields() {
        let mut value = json!({"ref": {"session_id": "target"}});
        attach_routing(&mut value, "target", &meta("origin", Some("plugin redirect")));
        assert_eq!(value["routed_session_id"], json!("target"));
        assert_eq!(value["routed_from_session_id"], json!("origin"));
        assert_eq!(value["routing_reason"], json!("plugin redirect"));
    }
}
