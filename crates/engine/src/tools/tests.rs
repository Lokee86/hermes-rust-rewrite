#[test]
fn a_growing_attachment_is_refused_instead_of_silently_truncated() {
    let bytes = vec![0; super::MAX_READ_BYTES + 1];
    assert_eq!(super::read_bounded(&bytes[1..]).unwrap().len(), super::MAX_READ_BYTES);
    assert!(super::read_bounded(bytes.as_slice()).unwrap_err().to_string().contains("1 MiB"));
}

#[cfg(windows)]
#[test]
fn idle_context_allows_deletion_and_refuses_replaced_workspace() {
    use super::*;
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let context = Context::new(&workspace).unwrap();
    std::fs::remove_dir(&workspace).unwrap();
    assert!(validate("list_directory", &json!({}), &context).is_err());
    drop(context);

    std::fs::create_dir(&workspace).unwrap();
    let context = Context::new(&workspace).unwrap();
    let moved = parent.path().join("original");
    std::fs::rename(&workspace, &moved).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    assert!(validate("list_directory", &json!({}), &context).is_err());
    assert!(invoke("list_directory", &json!({}), &context).is_err());
}
use super::*;
use tempfile::TempDir;

mod edits;

fn workspace() -> (TempDir, Context) {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::new(directory.path()).unwrap();
    (directory, context)
}

fn read(context: &Context, path: &str) -> Value {
    invoke("read_file", &json!({"path":path}), context).unwrap()
}

#[test]
fn set_workspace_root_moves_tool_invocation_to_the_new_root() {
    let old = TempDir::new().unwrap();
    let next = TempDir::new().unwrap();
    std::fs::write(old.path().join("old-only.txt"), "old").unwrap();
    std::fs::write(next.path().join("new-only.txt"), "new").unwrap();
    let mut context = Context::new(old.path()).unwrap();
    assert!(invoke("read_file", &json!({"path":"new-only.txt"}), &context).is_err());
    context.hinted.lock().unwrap().insert(old.path().to_owned());
    context.set_workspace_root(next.path()).unwrap();
    assert!(context.hinted.lock().unwrap().is_empty());
    assert_eq!(context.workspace_root(), next.path().canonicalize().unwrap().as_path());
    let listing = invoke("list_directory", &json!({}), &context).unwrap();
    let names: Vec<_> = listing["entries"].as_array().unwrap().iter()
        .map(|entry| entry["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["new-only.txt"]);
    assert!(read(&context, "new-only.txt")["content"].as_str().unwrap().contains("new"));
    assert!(invoke("read_file", &json!({"path":"old-only.txt"}), &context).is_err());
    // A failed move leaves the live root untouched.
    assert!(context.set_workspace_root(next.path().join("missing")).is_err());
    assert_eq!(context.workspace_root(), next.path().canonicalize().unwrap().as_path());
}

#[test]
fn adopting_a_directory_keeps_observations_and_approval_private() {
    let (old, mut current) = workspace();
    let (target, opened) = workspace();
    std::fs::write(old.path().join("item"), "old").unwrap();
    std::fs::write(target.path().join("item"), "new").unwrap();
    let _ = read(&current, "item");
    let _ = read(&opened, "item");
    current.write_approved = true;
    current.hinted.lock().unwrap().insert(old.path().to_owned());
    let prior = current.clone();
    current.adopt_workspace(&opened);
    assert_eq!(current.root, opened.root);
    assert_eq!(current.input_root, opened.input_root);
    assert!(Arc::ptr_eq(&current.dir, &opened.dir));
    assert!(!current.write_approved);
    assert!(current.hinted.lock().unwrap().is_empty());
    assert!(current.observations.lock().unwrap().is_empty());
    assert!(!prior.observations.lock().unwrap().is_empty());
    assert!(!opened.observations.lock().unwrap().is_empty());
    assert!(read(&current, "item")["content"].as_str().unwrap().contains("new"));
}

#[test]
fn file_tools_protect_only_profile_root_migration_state() {
    let (dir, context) = workspace();
    let profile = dir.path().join("profiles/selected");
    std::fs::create_dir_all(&profile).unwrap();
    let context = context.with_checkpoints(&profile, false, 1).unwrap().with_write_approval(true);
    for folder in ["backend_migration", "profiles/other/backend_migration", "project/backend_migration"] {
        std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        std::fs::write(dir.path().join(folder).join("note"), "fixture").unwrap();
    }
    for path in ["backend_migration/note", "profiles/other/backend_migration/note"] {
        assert!(invoke("read_file", &json!({"path":path}), &context).is_err());
    }
    assert!(invoke("write_file", &json!({"path":"profiles/selected/BACKEND_MIGRATION.JSON","content":"marker"}), &context).is_err());
    let listing = invoke("list_directory", &json!({"path":"profiles/other"}), &context).unwrap();
    assert!(listing["entries"].as_array().unwrap().is_empty());
    assert_eq!(listing["skipped_entries"], 1);
    assert!(read(&context, "project/backend_migration/note")["content"].as_str().unwrap().contains("fixture"));
}

#[test]
fn approved_file_writes_keep_a_restorable_checkpoint() {
    let (directory, context) = workspace();
    let profile = tempfile::tempdir().unwrap();
    let context = context.with_checkpoints(profile.path(), true, 1).unwrap().with_write_approval(true);
    let result = invoke("write_file", &json!({"path":"saved.txt","content":"saved content"}), &context).unwrap();
    assert_eq!(result["checkpoint_ready"], true);
    let store = crate::checkpoint::Store::open(profile.path(), 1).unwrap();
    let saved = store.list().unwrap().pop().unwrap();
    assert!(saved.ready);
    let plan = store.prepare_restore(&saved.id).unwrap();
    store.restore(&plan, true).unwrap();
    assert!(!directory.path().join("saved.txt").exists());
}

#[test]
fn registry_has_mercury_names_and_closed_json_schemas() {
    let specs = tool_specs();
    assert_eq!(specs.len(), 9);
    for spec in &specs {
        assert_eq!(spec["type"], "function");
        assert_eq!(spec["function"]["parameters"]["type"], "object");
        assert_eq!(
            spec["function"]["parameters"]["additionalProperties"],
            false
        );
    }
    for name in [
        "get_current_time",
        "read_file",
        "search_files",
        "write_file",
        "patch",
        "skills_list",
        "skill_view",
        "skill_manage",
    ] {
        assert!(specs.iter().any(|spec| spec["function"]["name"] == name));
    }
}

#[test]
fn a_path_glob_matches_from_the_default_search_folder() {
    let (directory, context) = workspace();
    std::fs::create_dir(directory.path().join("src")).unwrap();
    std::fs::write(directory.path().join("src/a.rs"), "foo\n").unwrap();
    std::fs::write(directory.path().join("b.rs"), "foo\n").unwrap();
    let found = invoke("search_files", &json!({"pattern":"foo","file_glob":"src/*.rs"}), &context).unwrap().to_string();
    assert!(found.contains("a.rs") && !found.contains("b.rs"), "{found}");
}

#[test]
fn clock_and_validation_do_not_need_write_authority() {
    let (_directory, context) = workspace();
    let result = invoke("get_current_time", &json!({}), &context).unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(result["utc"].as_str().unwrap()).is_ok());
    assert!(result["utc"].as_str().unwrap().ends_with('Z'));
    assert!(
        !validate("get_current_time", &json!({}), &context)
            .unwrap()
            .mutates_workspace
    );
    assert!(validate("get_current_time", &json!({"command":"anything"}), &context).is_err());
    assert!(validate("terminal", &json!({"command":"pwd"}), &context).is_err());
    assert!(validate("read_file", &json!({"path":"../outside"}), &context).is_err());
    assert!(validate("read_file", &json!({"path":"/etc/passwd"}), &context).is_err());
    assert!(validate("read_file", &json!({"path":"file","offset":0}), &context).is_err());
    assert!(
        validate(
            "search_files",
            &json!({"pattern":"x","limit":201}),
            &context
        )
        .is_err()
    );
    assert!(
        validate(
            "write_file",
            &json!({"path":"x","content":"ok","approved":true}),
            &context
        )
        .is_err()
    );
}

#[test]
fn writes_require_explicit_ephemeral_approval() {
    let (directory, context) = workspace();
    let arguments = json!({"path":"notes/new.txt","content":"hello\n"});
    let approval = validate("write_file", &arguments, &context).unwrap();
    assert!(approval.mutates_workspace);
    assert!(approval.summary.contains("6 UTF-8 bytes"));
    assert!(
        invoke("write_file", &arguments, &context)
            .unwrap_err()
            .to_string()
            .contains("explicit approval")
    );
    assert!(!directory.path().join("notes").exists());
    let approved = context.with_write_approval(true);
    assert_eq!(
        invoke("write_file", &arguments, &approved).unwrap()["created"],
        true
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("notes/new.txt")).unwrap(),
        "hello\n"
    );
    assert!(invoke("write_file", &arguments, &context).is_err());
    assert!(
        invoke(
            "write_file",
            &arguments,
            &approved.with_write_approval(false)
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read_dir(directory.path().join("notes"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn overwrite_requires_complete_current_read_and_preserves_external_edits() {
    let (directory, context) = workspace();
    let path = directory.path().join("note.txt");
    std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
    let approved = context.with_write_approval(true);
    let arguments = json!({"path":"note.txt","content":"replacement\n"});
    assert!(
        invoke("write_file", &arguments, &approved)
            .unwrap_err()
            .to_string()
            .contains("has not been read")
    );
    let first = invoke("read_file", &json!({"path":"note.txt","limit":1}), &context).unwrap();
    assert_eq!(first["next_offset"], 2);
    assert!(
        invoke("write_file", &arguments, &approved)
            .unwrap_err()
            .to_string()
            .contains("partially read")
    );
    invoke(
        "read_file",
        &json!({"path":"note.txt","offset":2}),
        &context,
    )
    .unwrap();
    std::fs::write(&path, "user edit\n").unwrap();
    assert!(
        invoke("write_file", &arguments, &approved)
            .unwrap_err()
            .to_string()
            .contains("changed since")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "user edit\n");
    read(&context, "note.txt");
    assert_eq!(
        invoke("write_file", &arguments, &approved).unwrap()["verified"],
        true
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement\n");
}

#[test]
fn rereading_a_changed_page_invalidates_previous_page_coverage() {
    let (directory, context) = workspace();
    let path = directory.path().join("note.txt");
    std::fs::write(&path, "one\ntwo\n").unwrap();
    invoke("read_file", &json!({"path":"note.txt","limit":1}), &context).unwrap();
    std::fs::write(&path, "new one\ntwo\n").unwrap();
    invoke(
        "read_file",
        &json!({"path":"note.txt","offset":2}),
        &context,
    )
    .unwrap();
    let error = invoke(
        "write_file",
        &json!({"path":"note.txt","content":"x"}),
        &context.with_write_approval(true),
    )
    .unwrap_err();
    assert!(error.to_string().contains("partially read"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "new one\ntwo\n");
}

#[test]
fn read_pagination_utf8_binary_and_size_bounds() {
    let (directory, context) = workspace();
    std::fs::write(directory.path().join("text.txt"), "alpha\r\nβeta\nlast").unwrap();
    let result = invoke(
        "read_file",
        &json!({"path":"text.txt","offset":2,"limit":1}),
        &context,
    )
    .unwrap();
    assert_eq!(result["content"], "2|βeta\n");
    assert_eq!(result["total_lines"], 3);
    assert_eq!(result["next_offset"], 3);
    std::fs::write(directory.path().join("empty"), "").unwrap();
    assert_eq!(read(&context, "empty")["total_lines"], 0);
    std::fs::write(directory.path().join("binary"), [0_u8, 1, 2]).unwrap();
    assert!(invoke("read_file", &json!({"path":"binary"}), &context).is_err());
    std::fs::write(
        directory.path().join("huge"),
        vec![b'x'; MAX_READ_BYTES + 1],
    )
    .unwrap();
    assert!(invoke("read_file", &json!({"path":"huge"}), &context).is_err());
    assert!(
        validate(
            "write_file",
            &json!({"path":"x","content":"x".repeat(MAX_WRITE_BYTES + 1)}),
            &context
        )
        .is_err()
    );
    let absolute = context.workspace_root().join("text.txt");
    assert!(invoke("read_file", &json!({"path":absolute}), &context).is_ok());
}

#[test]
fn list_and_literal_content_or_glob_search_are_bounded() {
    let (directory, context) = workspace();
    std::fs::create_dir(directory.path().join("src")).unwrap();
    std::fs::create_dir(directory.path().join("node_modules")).unwrap();
    std::fs::write(
        directory.path().join("src/a.rs"),
        "Needle [literal]\nsecond needle\n",
    )
    .unwrap();
    std::fs::write(directory.path().join("src/b.txt"), "Needle\n").unwrap();
    std::fs::write(directory.path().join("node_modules/ignored.rs"), "Needle\n").unwrap();
    let listing = invoke("list_directory", &json!({"path":"src","limit":1}), &context).unwrap();
    assert_eq!(listing["entries"][0]["name"], "a.rs");
    assert_eq!(listing["truncated"], true);
    let literal = invoke(
        "search_files",
        &json!({"pattern":"[literal]","file_glob":"*.rs"}),
        &context,
    )
    .unwrap();
    assert_eq!(literal["matches"].as_array().unwrap().len(), 1);
    assert_eq!(literal["matches"][0]["line"], 1);
    let limited = invoke(
        "search_files",
        &json!({"pattern":"needle","case_sensitive":false,"limit":1}),
        &context,
    )
    .unwrap();
    assert_eq!(limited["matches"].as_array().unwrap().len(), 1);
    assert_eq!(limited["truncated"], true);
    let files = invoke(
        "search_files",
        &json!({"pattern":"*.rs","target":"files"}),
        &context,
    )
    .unwrap();
    assert_eq!(files["matches"].as_array().unwrap().len(), 1);
    assert!(
        files["matches"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("src/a.rs")
    );
}

#[test]
fn discovers_skills_and_reads_scoped_references_without_executing_them() {
    let (directory, context) = workspace();
    let root = directory.path().join(".agents/skills/writing");
    std::fs::create_dir_all(root.join("references")).unwrap();
    std::fs::write(root.join("SKILL.md"), "---\nname: writing\ndescription: >\n  Draft clear prose\n  with examples.\ncategory: communication\n---\n# Writing\nRead the reference.\n").unwrap();
    std::fs::write(root.join("references/example.md"), "reference text\n").unwrap();
    let listing = invoke(
        "skills_list",
        &json!({"category":"communication"}),
        &context,
    )
    .unwrap();
    assert_eq!(listing["skills"].as_array().unwrap().len(), 1);
    assert_eq!(
        listing["skills"][0]["description"],
        "Draft clear prose with examples."
    );
    let result = invoke("skill_view", &json!({"name":"writing"}), &context).unwrap();
    assert!(result["content"].as_str().unwrap().contains("# Writing"));
    assert_eq!(result["linked_files"][0], "references/example.md");
    let reference = invoke(
        "skill_view",
        &json!({"name":"writing","file_path":"references/example.md"}),
        &context,
    )
    .unwrap();
    assert_eq!(reference["content"], "1|reference text\n");
    assert!(
        validate(
            "skill_view",
            &json!({"name":"writing","file_path":"../outside.txt"}),
            &context
        )
        .is_err()
    );
    assert!(validate("skill_view", &json!({"name":"../outside"}), &context).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_escapes_are_rejected_for_read_write_search_and_skills() {
    use std::os::unix::fs::symlink;
    let (directory, context) = workspace();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "external\n").unwrap();
    std::fs::write(
        outside.path().join("SKILL.md"),
        "---\nname: external\n---\n",
    )
    .unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();
    symlink(
        outside.path().join("secret"),
        directory.path().join("alias"),
    )
    .unwrap();
    for path in ["escape/secret", "alias"] {
        assert!(invoke("read_file", &json!({"path":path}), &context).is_err());
        assert!(
            invoke(
                "write_file",
                &json!({"path":path,"content":"overwritten"}),
                &context.with_write_approval(true)
            )
            .is_err()
        );
    }
    assert!(
        invoke(
            "write_file",
            &json!({"path":"escape/new","content":"bad"}),
            &context.with_write_approval(true)
        )
        .is_err()
    );
    assert!(
        invoke(
            "search_files",
            &json!({"pattern":"external","path":"escape"}),
            &context
        )
        .is_err()
    );
    assert!(
        invoke("search_files", &json!({"pattern":"external"}), &context).unwrap()["matches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        invoke("skills_list", &json!({}), &context).unwrap()["skills"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret")).unwrap(),
        "external\n"
    );
    assert!(!outside.path().join("new").exists());
}

#[cfg(unix)]
#[test]
fn paths_changed_to_symlinks_after_validation_are_rejected() {
    use std::os::unix::fs::symlink;
    let (directory, context) = workspace();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("nested")).unwrap();
    let args = json!({"path":"nested/new","content":"bad"});
    validate("write_file", &args, &context).unwrap();
    std::fs::remove_dir(directory.path().join("nested")).unwrap();
    symlink(outside.path(), directory.path().join("nested")).unwrap();
    assert!(invoke("write_file", &args, &context.with_write_approval(true)).is_err());
    assert!(!outside.path().join("new").exists());
}
