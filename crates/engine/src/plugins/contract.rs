//! The published extension contract: which contribution classes this host accepts, and which
//! it declares unsupported before a plugin's `register()` runs.
//!
//! The contract is data, checked in at `assets/plugin-sdk-contract.json` so the Python host can
//! be compared to the same bytes. A plugin author reads the table instead of guessing at the
//! stock Python API: each row names one class of contribution, whether this build takes it, and
//! when a registration takes effect. The host process publishes the same payload from its
//! `initialize` reply (`capabilities.experimental.hermes.contract`), readable as `ctx.contract`
//! inside `register`, and `plugins.list` returns it as `contract`.
//!
//! Bump `version` in the asset whenever a row changes. Adding a class is additive for readers
//! that key by class name; changing a status or an activation boundary is not, so both need the
//! bump.
use serde_json::Value;

/// The published table, byte for byte: the same file the host tests compare their reply to.
pub const CONTRACT: &str = include_str!("../../assets/plugin-sdk-contract.json");

/// The contract as the wire publishes it.
pub fn table() -> Value {
    serde_json::from_str(CONTRACT).expect("the plugin SDK contract asset is valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows() -> Vec<Value> {
        table()["classes"].as_array().expect("the table has classes").clone()
    }

    #[test]
    fn the_published_table_names_every_class_with_a_status_and_a_boundary() {
        let table = table();
        assert_eq!(table["contract"], json!("hermes.plugin.sdk"), "a reader gates on this name");
        assert_eq!(table["version"], json!(2), "a published version is bumped, never reused");
        let names: Vec<_> = rows().iter().map(|row| row["class"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["tool", "command", "hook", "system_prompt_section", "context_reference",
            "memory_provider", "skill", "mcp_server", "messaging_platform", "model_provider",
            "terminal_provider", "browser_provider", "secret_store", "cron", "delegation", "desktop"]);
        for row in rows() {
            let status = row["status"].as_str().unwrap();
            let activation = row["activation"].as_str().unwrap();
            assert!(["supported", "accepted", "unsupported"].contains(&status), "{row}");
            assert!(["now", "next_session", "reload"].contains(&activation), "{row}");
            assert!(!row["note"].as_str().unwrap().trim().is_empty(), "every class explains itself: {row}");
            assert!(row["class"].as_str().unwrap().bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
                "a client keys on a snake case class name: {row}");
        }
        assert_eq!(names.iter().collect::<std::collections::BTreeSet<_>>().len(), names.len(),
            "a class is published once");
    }

    #[test]
    fn the_unsupported_list_is_exactly_the_classes_marked_unsupported() {
        let declared: Vec<_> = rows().iter()
            .filter(|row| row["status"] == json!("unsupported"))
            .map(|row| row["class"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(declared, ["model_provider", "terminal_provider", "browser_provider",
            "secret_store", "cron", "delegation", "desktop"],
            "an author checks this list before registering");
        let listed: Vec<_> = table()["unsupported"].as_array().unwrap().iter()
            .map(|class| class.as_str().unwrap().to_owned()).collect();
        assert_eq!(listed, declared, "the refusal list and the status column cannot disagree");
    }
}
