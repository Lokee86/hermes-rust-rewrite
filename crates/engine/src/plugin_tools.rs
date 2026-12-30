//! Tools contributed by optional native plugins (for example computer use). The core keeps the
//! admission: a registered plugin tool is advertised to the model, its arguments are parsed as a
//! JSON object, approval follows [`Tool::mutates`], hosted effects are fenced, and the plugin is
//! told which profile and session it acts for. The plugin owns the schema, the arguments and the
//! effect, and enforces target identity and leases through the core's own APIs.
use anyhow::Result;
use serde_json::Value;
use std::path::Path;

/// The machine-scoped permission one call needs: the named target machine and the action.
/// Core asks [``crate::machine_access``] under this scope before the plugin may act.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    pub machine: String,
    pub action: crate::machine_access::Action,
}

pub trait Tool: Send + Sync {
    /// The tool name the model calls.
    fn name(&self) -> &str;
    /// OpenAI-compatible function schema advertised while the plugin is registered.
    fn spec(&self) -> Value;
    /// Whether these arguments change anything away from the user's files: Smart mode asks
    /// before a call that does.
    fn mutates(&self, args: &Value) -> bool;
    /// Lifecycle notifications are scoped to the conversation. Slow cleanup runs off the peer lock.
    fn viewer_opened(&self, _profile: &Path, _session: &str) {}
    fn viewer_detached(&self, _profile: &Path, _session: &str, _close: bool) -> Option<Box<dyn FnOnce() + Send>> { None }
    fn shutdown(&self) {}
    /// Run one approved call for `profile` (the session's profile root) and `session` (the
    /// conversation id when the turn has one). Return binary media in MCP-style
    /// `content` blocks so attachments stay separate from the bounded text summary.
    fn invoke(&self, args: &Value, profile: &Path, session: Option<&str>) -> Result<Value>;
    /// The machine-scoped permission this call needs, when the plugin gates on Core's broker.
    /// `None` means the call needs no machine permission.
    fn access(&self, _args: &Value) -> Option<Access> { None }
    /// Whether this profile's configuration allows unattended access for the plugin: Core then
    /// records a standing grant for the session instead of asking for one call.
    fn unattended(&self, _profile: &Path) -> bool { false }
}
