//! `mercury-gateway profile` - install, update and describe a profile distribution.
//!
//! A distribution is a directory or repository whose root holds `distribution.yaml`. The command
//! works on the profile store before any gateway starts, so it needs no running owner.
use super::existing_dir;
use anyhow::{Context, Result, bail};
use mercury_engine::settings::managed::Effective;
use mercury_library::{Library, distribution::Report};
use std::{path::{Path, PathBuf}};

const HELP: &str = "Usage: mercury-gateway profile <install|update|show|settings> [options]

  profile install <source> [--name NAME] [--json]
  profile update <name> [--force-config] [--json]
  profile show <name> [--json]
  profile settings <name> [--key KEY] [--json]

<source> is a git URL (github.com/owner/repo, https://..., git@...) or a directory whose root
holds distribution.yaml. Install copies the distribution's authored files into a new profile;
update refreshes them from the recorded source. The profile keeps its own settings, skills,
sessions and credentials: only distribution-owned files are written, and config.yaml is kept
unless --force-config asks for the author's copy.

profile settings lists each effective setting with the source that decides it: a local
managed/config.json pin, the remote configuration an optional management plugin installed, the
profile's own file, or the default.

  --data-dir PATH  Use the profile store at PATH instead of the current profile.
  --key KEY        Report only this setting.
  --json           Print the structured result instead of the summary.";

pub(super) async fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<String> = args.collect();
    let text = execute(&existing_dir()?, &args)?;
    if !text.is_empty() {
        println!("{text}");
    }
    Ok(())
}

/// Run one `profile` command against the store at `root`, answering what the operator reads. A
/// command that failed changed nothing: the library refuses before its first write.
pub(super) fn execute(root: &Path, args: &[String]) -> Result<String> {
    let mut store = root.to_owned();
    let mut json = false;
    let mut force_config = false;
    let mut name = None;
    let mut key = None;
    let mut words: Vec<String> = Vec::new();
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--data-dir" => store = PathBuf::from(args.next().context("--data-dir requires a path")?),
            "--json" => json = true,
            "--force-config" => force_config = true,
            "--name" => name = Some(args.next().context("--name requires a profile name")?.to_owned()),
            "--key" => key = Some(args.next().context("--key requires a setting name")?.to_owned()),
            "--help" | "-h" => return Ok(HELP.to_owned()),
            word => words.push(word.to_owned()),
        }
    }
    // A named profile's own home is not a store: installing from inside one publishes at the
    // registry that owns it instead of creating a nested one.
    let library = Library::open(&store)?.registry()?;
    let (command, subject) = match words.as_slice() {
        [command, subject, rest @ ..] => {
            if !rest.is_empty() {
                bail!("Use `mercury-gateway profile --help` for the supported options");
            }
            (command.as_str(), Some(subject.as_str()))
        }
        [command] => (command.as_str(), None),
        [] => return Ok(HELP.to_owned()),
    };
    match (command, subject) {
        ("install", Some(source)) => Ok(summary(&library.install_distribution(source, name.as_deref())?, json)?),
        ("update", Some(profile)) => Ok(summary(&library.update_distribution(profile, force_config)?, json)?),
        ("show", Some(profile)) => show(&library, profile, json),
        ("settings", Some(profile)) => settings(&library, profile, key.as_deref(), json),
        ("install" | "update" | "show" | "settings", None) => bail!("Usage: mercury-gateway profile {command} takes a {}", if command == "install" { "source" } else { "profile name" }),
        _ => Ok(HELP.to_owned()),
    }
}

fn summary(report: &Report, json: bool) -> Result<String> {
    if json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(report)?));
    }
    let mut lines = vec![format!("Installed {} {} from {}", report.name, report.version, report.source)];
    for (label, paths) in [("written", &report.written), ("kept", &report.kept), ("excluded", &report.excluded)] {
        if !paths.is_empty() {
            lines.push(format!("  {label}: {}", paths.join(", ")));
        }
    }
    if !report.review.is_empty() {
        lines.push(format!("  Review local edits against {} (local copies kept): {}", report.source, report.review.join(", ")));
    }
    if !report.managed_reviews.is_empty() {
        lines.push(format!("  Pending managed skill reviews: {}", report.managed_reviews.join(", ")));
    }
    if !report.jobs.is_empty() {
        lines.push(format!("  cron jobs: {}", report.jobs.join(", ")));
    }
    if report.env_example {
        lines.push(format!("  wrote {ENV_EXAMPLE} from the manifest's env_requires"));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

const ENV_EXAMPLE: &str = ".env.EXAMPLE";

fn show(library: &Library, profile: &str, json: bool) -> Result<String> {
    let Some(manifest) = library.distribution(profile)? else {
        return Ok(format!("{profile} is not a distribution\n"));
    };
    if json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(&manifest)?));
    }
    let mut lines = vec![
        format!("Distribution: {}", manifest.name),
        format!("Version: {}", manifest.version),
        format!("Description: {}", manifest.description),
        format!("Author: {}", manifest.author),
        format!("Source: {}", manifest.source),
        format!("Installed: {}", manifest.installed_at),
        format!("Requires: {}", manifest.hermes_requires),
    ];
    for requirement in &manifest.env_requires {
        let kind = if requirement.required { "required" } else { "optional" };
        lines.push(format!("  {} ({kind}) {}", requirement.name, requirement.description));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn settings(library: &Library, profile: &str, key: Option<&str>, json: bool) -> Result<String> {
    let report = library.effective_settings(profile)?;
    let entries: Vec<&Effective> = match key {
        Some(key) => {
            let found: Vec<&Effective> = report.entries.iter().filter(|entry| entry.key == key).collect();
            anyhow::ensure!(!found.is_empty(), "Unknown setting {key}");
            found
        }
        None => report.entries.iter().collect(),
    };
    if json {
        let document = serde_json::json!({ "settings": entries, "problems": report.problems });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&document)?));
    }
    let mut lines: Vec<String> = entries.iter().map(|entry| format!("{} = {} ({})", entry.key, entry.value, entry.source)).collect();
    lines.extend(report.problems.iter().map(|problem| format!("warning: {problem}")));
    Ok(format!("{}\n", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn authored(root: &Path, soul: &str) {
        for (path, body) in [
            (
                "distribution.yaml",
                r#"name: research
version: 1.0.0
description: Research agent
author: Ada
hermes_requires: ">=0.12.0"
source: /srv/research
env_requires:
  - name: OPENAI_API_KEY
    description: Model access
  - name: SERPAPI_KEY
    required: false
"#,
            ),
            ("SOUL.md", soul),
            ("config.yaml", "model: one\n"),
            (".env", "OPENAI_API_KEY=fixture-value-not-a-key\n"),
        ] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, body).unwrap();
        }
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn install_then_update_report_what_landed_and_what_was_left_alone() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let source = temporary.path().join("source");
        fs::create_dir_all(&source).unwrap();
        authored(&source, "First.\n");

        let installed = execute(&store, &words(&["install", &source.to_string_lossy(), "--json"])).unwrap();
        let report: serde_json::Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(report["name"], serde_json::json!("research"), "{installed}");
        assert_eq!(report["written"], serde_json::json!(["SOUL.md", "config.yaml"]), "{installed}");
        assert_eq!(report["excluded"], serde_json::json!([".env"]), "{installed}");
        assert!(!installed.contains("fixture-value-not-a-key"), "the report carries no shipped value: {installed}");

        fs::write(source.join("SOUL.md"), "Second.\n").unwrap();
        let recorded = Library::open(&store).unwrap().distribution("research").unwrap().unwrap();
        let updated = execute(&store, &words(&["update", "research"])).unwrap();
        assert_eq!(
            updated,
            format!("Installed research 1.0.0 from {}\n  written: SOUL.md\n  kept: config.yaml\n  excluded: .env\n", recorded.source),
            "{updated}"
        );
        assert_eq!(fs::read_to_string(store.join("profiles/research/SOUL.md")).unwrap(), "Second.\n");
    }

    #[test]
    fn a_forced_update_takes_the_authors_configuration() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let source = temporary.path().join("source");
        fs::create_dir_all(&source).unwrap();
        authored(&source, "First.\n");
        execute(&store, &words(&["install", &source.to_string_lossy()])).unwrap();
        fs::write(source.join("config.yaml"), "model: two\n").unwrap();

        let updated = execute(&store, &words(&["update", "research", "--force-config"])).unwrap();
        assert!(updated.contains("written: SOUL.md, config.yaml"), "the author's configuration is written: {updated}");
        assert_eq!(fs::read_to_string(store.join("profiles/research/config.yaml")).unwrap(), "model: two\n");
    }

    #[test]
    fn install_names_the_profile_and_show_describes_it() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let source = temporary.path().join("source");
        fs::create_dir_all(&source).unwrap();
        authored(&source, "First.\n");
        execute(&store, &words(&["install", &source.to_string_lossy(), "--name", "desk"])).unwrap();

        let shown = execute(&store, &words(&["show", "desk"])).unwrap();
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            (lines[0], lines[1], lines[2], lines[3], lines[6], lines[7], lines[8]),
            (
                "Distribution: desk",
                "Version: 1.0.0",
                "Description: Research agent",
                "Author: Ada",
                "Requires: >=0.12.0",
                "  OPENAI_API_KEY (required) Model access",
                "  SERPAPI_KEY (optional) ",
            ),
            "{shown}"
        );
        let recorded = Library::open(&store).unwrap().distribution("desk").unwrap().unwrap();
        assert_eq!(lines[4], format!("Source: {}", recorded.source), "{shown}");
        assert!(lines[5].starts_with("Installed: ") && lines[5].ends_with('Z'), "{shown}");
        assert_eq!(lines.len(), 9, "{shown}");
        let json = execute(&store, &words(&["show", "desk", "--json"])).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!((manifest["name"].as_str(), manifest["author"].as_str()), (Some("desk"), Some("Ada")));

        let plain = execute(&store, &words(&["show", "default"])).unwrap();
        assert_eq!(plain, "default is not a distribution\n");
    }



    #[test]
    fn summary_names_kept_conflicts_and_pending_reviews_in_both_formats() {
        let report = Report {
            review: vec!["skills/notes/references/guide.md".into()],
            managed_reviews: vec!["review-1".into()],
            ..Default::default()
        };
        let human = summary(&report, false).unwrap();
        assert!(human.contains("local copies kept") && human.contains(&report.review[0]));
        assert!(human.contains("review-1"));
        let json: serde_json::Value = serde_json::from_str(&summary(&report, true).unwrap()).unwrap();
        assert_eq!(json["review"][0], report.review[0]);
        assert_eq!(json["managed_reviews"][0], "review-1");
    }

    #[test]
    fn a_summary_names_the_generated_environment_example() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let source = temporary.path().join("source");
        fs::create_dir_all(&source).unwrap();
        for (path, body) in [
            ("distribution.yaml", "name: agent\nversion: 1.0.0\nenv_requires:\n  - name: OPENAI_API_KEY\n    description: Model access\n"),
            ("SOUL.md", "Run.\n"),
        ] {
            fs::write(source.join(path), body).unwrap();
        }

        let text = execute(&store, &words(&["install", &source.to_string_lossy()])).unwrap();
        let recorded = Library::open(&store).unwrap().distribution("agent").unwrap().unwrap();
        assert_eq!(
            text,
            format!(
                "Installed agent 1.0.0 from {}\n  written: SOUL.md\n  wrote .env.EXAMPLE from the manifest's env_requires\n",
                recorded.source
            ),
            "{text}"
        );
    }

    #[test]
    fn a_store_selected_inside_a_named_profile_publishes_at_its_registry() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let source = temporary.path().join("source");
        fs::create_dir_all(&source).unwrap();
        authored(&source, "First.\n");
        let library = Library::open(&store).unwrap();
        library.create_profile("desk").unwrap();

        execute(&store.join("profiles").join("desk"), &words(&["install", &source.to_string_lossy()])).unwrap();
        assert!(store.join("profiles/research/SOUL.md").is_file(), "the profile lands in the registry");
        assert!(!store.join("profiles/desk/profiles").exists(), "no nested registry is created");
    }

    #[test]
    fn a_command_with_no_subject_or_an_unknown_one_answers_usage() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        assert_eq!(execute(&store, &words(&[])).unwrap(), HELP.to_owned());
        assert_eq!(execute(&store, &words(&["--help"])).unwrap(), HELP.to_owned());
        assert_eq!(execute(&store, &words(&["wibble"])).unwrap(), HELP.to_owned());
        for command in ["install", "update", "show", "settings"] {
            let error = format!("{:#}", execute(&store, &words(&[command])).unwrap_err());
            assert!(error.contains("takes a"), "{error}");
        }
        let error = format!("{:#}", execute(&store, &words(&["show", "desk", "extra"])).unwrap_err());
        assert!(error.contains("--help"), "{error}");
        let error = format!("{:#}", execute(&store, &words(&["install"])).unwrap_err());
        assert!(error.contains("takes a source"), "{error}");
        let torn = execute(&store, &words(&["--data-dir"])).unwrap_err();
        assert!(format!("{torn:#}").contains("--data-dir requires a path"));
        let unnamed = execute(&store, &words(&["install", "source", "--name"])).unwrap_err();
        assert!(format!("{unnamed:#}").contains("--name requires a profile name"));
    }

    #[test]
    fn profile_settings_report_each_profiles_value_and_source() {
        let temporary = tempfile::tempdir().unwrap();
        let store = temporary.path().join("store");
        let registry = Library::open(&store).unwrap().registry().unwrap();
        registry.create_profile("alpha").unwrap();
        registry.create_profile("beta").unwrap();
        registry.create_profile("gamma").unwrap();
        let alpha = store.join("profiles/alpha");
        let beta = store.join("profiles/beta");
        mercury_engine::settings::ProfileSettings::update_dotted(&Library::open(&alpha).unwrap(), "approval_mode", serde_json::json!("off")).unwrap();
        mercury_engine::settings::ProfileSettings::update_dotted(&Library::open(&beta).unwrap(), "approval_mode", serde_json::json!("manual")).unwrap();
        fs::create_dir_all(alpha.join("managed")).unwrap();
        fs::write(alpha.join("managed/config.json"), r#"{"pins":{"approval_mode":"manual"}}"#).unwrap();

        let shown = execute(&store, &words(&["settings", "alpha", "--key", "approval_mode"])).unwrap();
        assert_eq!(shown, "approval_mode = \"manual\" (managed/config.json)\n", "{shown}");
        let shown = execute(&store, &words(&["settings", "beta", "--key", "approval_mode"])).unwrap();
        assert_eq!(shown, "approval_mode = \"manual\" (profile)\n", "{shown}");
        let shown = execute(&store, &words(&["settings", "gamma", "--key", "redact_secrets"])).unwrap();
        assert_eq!(shown, "redact_secrets = true (default)\n", "a profile with no stored file reports the default: {shown}");

        let json = execute(&store, &words(&["settings", "alpha", "--json"])).unwrap();
        let document: serde_json::Value = serde_json::from_str(&json).unwrap();
        let entries = document["settings"].as_array().unwrap();
        assert!(entries.iter().any(|entry| entry["key"] == "approval_mode" && entry["value"] == "manual" && entry["source"] == "managed/config.json"), "{json}");
        assert!(!json.contains("settings_version"), "the format version is not a setting");
        assert_eq!(document["problems"], serde_json::json!([]));

        fs::create_dir_all(store.join("profiles/gamma/managed")).unwrap();
        fs::write(store.join("profiles/gamma/managed/config.json"), "not json").unwrap();
        let json = execute(&store, &words(&["settings", "gamma", "--json"])).unwrap();
        let document: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(document["problems"], serde_json::json!(["managed/config.json: ignored, it is not a managed settings document"]));
        let shown = execute(&store, &words(&["settings", "gamma", "--key", "redact_secrets"])).unwrap();
        assert_eq!(shown, "redact_secrets = true (default)\nwarning: managed/config.json: ignored, it is not a managed settings document\n", "{shown}");

        let error = execute(&store, &words(&["settings", "alpha", "--key", "no_such_setting"])).unwrap_err();
        assert_eq!(format!("{error:#}"), "Unknown setting no_such_setting");
        let torn = execute(&store, &words(&["settings", "alpha", "--key"])).unwrap_err();
        assert!(format!("{torn:#}").contains("--key requires a setting name"));
    }
}
