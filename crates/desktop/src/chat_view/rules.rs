//! Small pure draft/listing predicates for the chat view.

use serde_json::Value;

/// `(audience_available, project_scope_available)` from a session-list reply. Project scopes are a
/// feature of the audience surface, so they stay off when it is off: a gateway that reports the one
/// without the other never gets project-scoped listings.
pub(super) fn scope_flags(rows: &Value) -> (bool, bool) {
    let audience = rows["audience_available"].as_bool() == Some(true);
    (audience, rows["project_scope_available"].as_bool() == Some(true) && audience)
}

/// A draft belongs to a session that has nothing in it yet, and only to a local one: a remote chat
/// exists on the backend the moment it is created, so opening it is never a draft.
pub(super) fn draft_after_open(empty: bool, remote: bool) -> bool {
    empty && !remote
}

/// A draft survives a snapshot only while the session is still empty and nothing is running.
pub(super) fn still_draft(was_draft: bool, empty: bool, running: bool) -> bool {
    was_draft && empty && !running
}

/// A workspace group needs a path to name itself after.
pub(super) fn has_workspace(path: &str) -> bool {
    !path.trim().is_empty()
}
