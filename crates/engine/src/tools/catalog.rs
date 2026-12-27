use super::{Value, tool_specs};

/// Every built-in tool schema: the file/skill subset in [`tool_specs`]
/// plus the process and memory tools the engine registers separately.
/// Listing surfaces (`tools.show`) must use this so advertised tools
/// never appear missing.
pub fn builtin_tool_specs() -> Vec<Value> {
    let mut specs = tool_specs();
    specs.extend(crate::processes::specs(true));
    specs.push(crate::memory::MemoryStore::builtin_tool_spec());
    specs.push(crate::subagents::spec());
    specs.push(crate::channel_attachments::spec());
    specs.extend(crate::media_tools::TOOLS.iter().filter_map(|name| crate::media_tools::spec(name)));
    specs
}

/// One built-in tool's function schema by name, across all built-in sources.
pub fn builtin_tool_spec(name: &str) -> Option<Value> {
    builtin_tool_specs()
        .into_iter()
        .find(|spec| spec["function"]["name"].as_str() == Some(name))
        .map(|spec| spec["function"].clone())
}

/// One registered tool's function schema (`name`, `description`, `parameters`),
/// looked up by the name a caller passes. `None` when no registered tool matches.
pub fn tool_spec(name: &str) -> Option<Value> {
    tool_specs()
        .into_iter()
        .find(|spec| spec["function"]["name"].as_str() == Some(name))
        .map(|spec| spec["function"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_spec_looks_up_one_registered_tool() {
        let spec = tool_spec("read_file").unwrap();
        assert_eq!(spec["name"], "read_file");
        assert!(spec["description"].as_str().is_some_and(|d| d.contains("UTF-8")));
        assert_eq!(spec["parameters"]["properties"]["path"]["type"], "string");
        assert_eq!(spec["parameters"]["required"], json!(["path"]));
        assert!(tool_spec("no_such_tool").is_none());
    }

    #[test]
    fn builtin_tool_specs_cover_every_registered_source_once() {
        let specs = builtin_tool_specs();
        let names: Vec<&str> = specs
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        for expected in ["terminal", "process_manage", "memory", "delegate_task", "read_channel_attachment"] {
            assert!(names.contains(&expected), "builtin specs must include {expected}");
        }
        let unique: std::collections::BTreeSet<&&str> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "builtin specs must not repeat a tool");
        let terminal = builtin_tool_spec("terminal").expect("terminal spec");
        assert_eq!(terminal["name"], "terminal");
        let memory = builtin_tool_spec("memory").expect("memory spec");
        assert_eq!(memory["parameters"]["properties"]["target"]["enum"], json!(["memory", "user"]));
        assert!(builtin_tool_spec("definitely_not_a_tool_xyz").is_none());
    }
}
