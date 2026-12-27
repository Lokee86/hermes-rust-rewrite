//! Profile-level methods of the published gateway contract, over the native library.
//! Most reads need a native session. Changes need the private local client.
use super::*;
use mercury_engine::{bot_desktop, cron, free_tier::{self, FreeTier}, plugins, settings::ProfileSettings, skill_catalog, tools};

pub(super) const METHODS: &[&str] = &[
    "agents.list",
    "bot_delivery.list",
    "bot_relay.cancel",
    "bot_relay.deliver",
    "bot_relay.outbox.drain",
    "bot_relay.reply",
    "bot_relay.roster.sync",
    "bot_relay.settle",
    "command.complete",
    "command.dispatch",
    "command.resolve",
    "complete.path",
    "complete.slash",
    "config.get",
    "config.set",
    "config.show",
    "connectors.catalog",
    "connectors.list",
    "connectors.policy.get",
    "connectors.policy.set",
    "connectors.tools",
    "cron.cancel",
    "cron.manage",
    "cron.recover",
    "cron.status",
    "cron.submit",
    "delegation.pause",
    "delegation.status",
    "display.install",
    "display.lease.acquire",
    "display.lease.release",
    "display.start",
    "display.status",
    "display.stop",
    "display.thumbnail",
    "free_tier.ack_notice",
    "free_tier.challenge_result",
    "free_tier.provision",
    "free_tier.status",
    "i18n.catalog",
    "i18n.languages",
    "image.attach",
    "image.attach_bytes",
    "image.detach",
    "inbox.list",
    "inbox.read",
    "insights.get",
    "llm.oneshot",
    "machine.facts",
    "mcp.catalog",
    "mcp.servers.add",
    "mcp.servers.list",
    "mcp.servers.oauth.callback",
    "mcp.servers.oauth.cancel",
    "mcp.servers.oauth.poll",
    "mcp.servers.oauth.start",
    "mcp.servers.remove",
    "mcp.servers.set_api_key",
    "mcp.servers.status",
    "mcp.servers.test",
    "media.attach",
    "media.attach_bytes",
    "memory.notes",
    "model.options",
    "onboarding.state",
    "pdf.attach",
    "plugins.catalog.lookup",
    "plugins.list",
    "plugins.manage",
    "profiles.configure",
    "profiles.create",
    "profiles.describe",
    "profiles.get_asset",
    "profiles.list",
    "profiles.set_asset",
    "project.facts",
    "projects.add_folder",
    "projects.archive",
    "projects.create",
    "projects.delete",
    "projects.discover_repos",
    "projects.for_cwd",
    "projects.get",
    "projects.list",
    "projects.project_sessions",
    "projects.record_repos",
    "projects.remove_folder",
    "projects.set_active",
    "projects.set_primary",
    "projects.tree",
    "projects.update",
    "prompt.btw",
    "reload.env",
    "reload.mcp",
    "rollback.diff",
    "rollback.list",
    "rollback.session_diff",
    "rollback.restore",
    "session.archive",
    "session.branch_stored",
    "session.compress",
    "session.context.refresh",
    "session.context_breakdown",
    "session.delete",
    "session.most_recent",
    "session.prune",
    "session.save",
    "session.search",
    "session.search.rebuild",
    "session.set_hidden",
    "session.undo",
    "session.usage",
    "session.workspace.move",
    "setup.runtime_check",
    "setup.status",
    "skill.curator.configure",
    "skill.curator.consolidate",
    "skill.curator.pause",
    "skill.curator.pin",
    "skill.curator.restore",
    "skill.curator.resume",
    "skill.curator.status",
    "skill.learning.graph",
    "skill.protect",
    "skill.review.approve",
    "skill.review.get",
    "skill.review.list",
    "skill.review.reject",
    "skill.rollback",
    "skills.reload",
    "spawn_tree.list",
    "spawn_tree.load",
    "spawn_tree.save",
    "subagent.interrupt",
    "subagent.list",
    "subagent.roster",
    "subagent.steer",
    "subagent.tail",
    "system.battery",
    "terminal.resize",
    "tools.configure",
    "tools.list",
    "tools.show",
    "toolsets.list",
    "usage.bars",
    "verification.status",
    "worker.adopt",
    "worker.persist",
    "worker.register",
];

/// Methods reserved for the private profile client.
const PRIVATE: &[&str] = &[
    // Reads a file on this host.
    "media.attach",
    "mcp.servers.add",
    "mcp.servers.oauth.callback",
    "mcp.servers.oauth.cancel",
    "mcp.servers.oauth.poll",
    "mcp.servers.oauth.start",
    "mcp.servers.remove",
    "mcp.servers.set_api_key",
    "mcp.servers.test",
    "memory.notes",
    "session.search.rebuild",
    "profiles.configure", "profiles.create", "profiles.set_asset", "projects.add_folder", "projects.archive", "projects.create", "projects.delete", "projects.record_repos", "projects.remove_folder", "projects.set_active", "projects.set_primary", "projects.update", "rollback.restore", "spawn_tree.save",
    "session.archive", "session.branch_stored", "session.context.refresh", "session.delete", "session.prune", "session.save", "session.set_hidden", "session.workspace.move", "terminal.resize", "llm.oneshot", "complete.path", "rollback.diff", "config.set", "tools.configure",
    "skill.curator.configure", "skill.curator.consolidate", "skill.curator.pause", "skill.curator.pin", "skill.curator.restore",
    "skill.curator.resume", "skill.curator.status", "skill.learning.graph",
    "free_tier.provision", "free_tier.ack_notice", "free_tier.challenge_result",
    "display.install", "display.lease.acquire", "display.lease.release", "display.start", "display.stop", "display.thumbnail",
    "skill.protect", "skill.review.approve", "skill.review.get", "skill.review.list", "skill.review.reject", "skill.rollback",
    "connectors.policy.set",
    // Model key verbs change the active provider credential, like
    // `provider.set`: private local client only (the provider-admin
    // gate in `dispatch` still applies on top of this).
    "model.save_key", "model.disconnect",
    "worker.adopt", "worker.persist", "worker.register",
];

/// Settings keys a member peer may read, mirroring the `config.show` member filter.
const MEMBER_CONFIG_KEYS: &[&str] = &[
    "memory_provider", "checkpoints_enabled", "redact_secrets", "auto_archive", "auto_archive_days",
];

fn config_key(params: &Value) -> std::result::Result<String, RpcError> {
    let key = optional_string(params, "key")?.or(optional_string(params, "path")?);
    let key = key.map(str::trim).filter(|key| !key.is_empty())
        .ok_or_else(|| RpcError::invalid("key is required"))?;
    if key.split('.').any(|segment| segment.trim().is_empty()) {
        return Err(RpcError::invalid(format!("Invalid config key {key}")));
    }
    Ok(key.to_owned())
}

fn config_value<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in key.split('.') {
        current = match current {
            Value::Object(fields) => fields.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn require_idle_context(view: &View) -> std::result::Result<(), RpcError> {
    if view.running || view.authority.receipts.iter().any(|receipt| receipt.status != "terminal") {
        return Err(RpcError::fenced(
            "session_busy", "Finish or settle outstanding turns before changing the session context", view,
        ));
    }
    Ok(())
}

/// Whether `dir` is a code workspace. Upstream gates verification evidence on
/// `project.facts` for the cwd; Mercury has no project-facts probe, so a
/// version-control directory or a known build manifest is the local signal.
fn is_code_project(dir: &std::path::Path) -> bool {
    const MARKERS: &[&str] = &[
        ".git", "Cargo.toml", "package.json", "pyproject.toml", "setup.py", "go.mod",
        "pom.xml", "build.gradle", "build.gradle.kts", "Gemfile", "composer.json",
        "CMakeLists.txt",
    ];
    if !dir.is_dir() {
        return false;
    }
    if MARKERS.iter().any(|marker| dir.join(marker).exists()) {
        return true;
    }
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            name.ends_with(".csproj") || name.ends_with(".fsproj") || name.ends_with(".sln")
        })
    })
}

/// The verification kind of a terminal command, in upstream's keyword order
/// (`agent/verification_evidence.py`). Upstream only counts commands matching
/// the project's canonical verify commands; Mercury records no canonical list,
/// so kinds match whole tokens (or adjacent token pairs) instead of
/// substrings — `git checkout` must not fabricate a `check` pass. A
/// multi-stage shell command (`&&`, `||`, `;`, `|`) yields no kind: its exit
/// code belongs to the last stage and cannot prove an earlier stage ran.
fn verification_kind(command: &str) -> Option<&'static str> {
    let stages = shell_stages(command);
    if stages.len() != 1 {
        return None;
    }
    let tokens: Vec<String> = stages[0]
        .split_whitespace()
        .map(|token| {
            let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
            token.rsplit('/').next().unwrap_or(token).to_lowercase()
        })
        .filter(|token| !token.is_empty())
        .collect();
    // Kind words count only in command position: the program, a subcommand
    // of a program that actually executes checks (so `echo build` proves
    // nothing), the module after a python `-m`, or the target of `run` for
    // package runners. A kind word as a mere argument proves nothing ran.
    const SUBCOMMAND_PROGRAMS: &[&str] = &[
        "cargo", "go", "npm", "pnpm", "yarn", "bun", "deno", "make", "mvn", "mvnw",
        "gradle", "gradlew", "buck", "bazel", "dotnet", "poetry", "pipenv", "uv", "pdm",
    ];
    let mut spots = vec![0usize];
    if tokens.first().is_some_and(|token| SUBCOMMAND_PROGRAMS.contains(&token.as_str())) {
        spots.push(1);
    }
    if tokens.first().is_some_and(|token| token.starts_with("python"))
        && let Some(m) = tokens.iter().position(|token| token == "-m")
    {
        spots.push(m + 1);
    }
    if tokens.get(1).is_some_and(|token| token == "run")
        && tokens.first().is_some_and(|token| ["npm", "pnpm", "yarn", "bun", "deno", "poetry", "pipenv", "uv", "pdm"].contains(&token.as_str()))
    {
        spots.push(2);
    }
    let has = |word: &str| {
        spots
            .iter()
            .filter_map(|&index| tokens.get(index))
            .any(|token| token == word)
    };
    const KINDS: &[(&[&str], &str)] = &[
        (&["lint", "eslint", "ruff", "flake8", "clippy"], "lint"),
        (&["typecheck", "tsc", "mypy", "pyright"], "typecheck"),
        (&["build"], "build"),
        (&["fmt", "format"], "format"),
    ];
    for (words, kind) in KINDS {
        if words.iter().any(|word| has(word)) {
            return Some(kind);
        }
    }
    if has("check") && !has("test") {
        return Some("check");
    }
    const RUNNER_TOKENS: &[&str] = &["pytest", "jest", "vitest", "unittest", "ctest", "phpunit", "rspec"];
    if RUNNER_TOKENS.iter().any(|runner| has(runner)) {
        return Some("test");
    }
    const RUNNER_PAIRS: &[&str] = &[
        "cargo", "go", "npm", "pnpm", "yarn", "bun", "mvn", "mvnw", "gradle", "gradlew",
        "make", "buck", "bazel", "dotnet",
    ];
    let paired = tokens
        .windows(2)
        .enumerate()
        .any(|(index, pair)| spots.contains(&index) && RUNNER_PAIRS.contains(&pair[0].as_str()) && pair[1] == "test");
    paired.then_some("test")
}

/// Split a shell command into stages on unquoted `&&`, `||`, `;`, and `|` —
/// but not on the `&` of a redirection such as `2>&1`.
fn shell_stages(command: &str) -> Vec<String> {
    let mut stages = Vec::new();
    let mut current = String::new();
    let mut single = false;
    let mut double = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ';' if !single && !double => {
                stages.push(std::mem::take(&mut current));
                continue;
            }
            '&' if !single && !double && chars.peek() == Some(&'&') => {
                chars.next();
                stages.push(std::mem::take(&mut current));
                continue;
            }
            '|' if !single && !double && chars.peek() != Some(&'>') => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                stages.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    stages.push(current);
    stages
        .into_iter()
        .map(|stage| stage.trim().to_owned())
        .filter(|stage| !stage.is_empty())
        .collect()
}

fn verification_scope(command: &str) -> &'static str {
    const EXTENSIONS: &[&str] = &[".py", ".js", ".jsx", ".ts", ".tsx", ".rs", ".go", ".java"];
    const PREFIXES: &[&str] = &["test_", "tests", "spec", "__tests__"];
    let targeted = command.split_whitespace().skip(1).any(|arg| {
        let arg = arg.trim_matches(|c| c == '\'' || c == '"' || c == ';');
        !arg.is_empty()
            && !arg.starts_with('-')
            && !arg.contains('=')
            && (arg.contains('/')
                || arg.contains('\\')
                || arg.contains("::")
                || EXTENSIONS.iter().any(|ext| arg.ends_with(ext))
                || PREFIXES.iter().any(|prefix| arg.starts_with(prefix)))
    });
    if targeted { "targeted" } else { "full" }
}

/// The latest verification evidence in a transcript: terminal calls whose own
/// recorded exit code proves a check ran, paired by call id with their result.
/// Returns the contract evidence row and when that entry was recorded.
fn verification_evidence(
    turns: &[mercury_engine::Turn],
    session_id: &str,
    root: &std::path::Path,
) -> Option<(Value, Option<chrono::DateTime<chrono::Utc>>)> {
    let root_path = root;
    let root = root.display().to_string();
    let mut latest = None;
    for turn in turns {
        let results: std::collections::BTreeMap<&str, &str> = turn
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { id, result, .. } => Some((id.as_str(), result.as_str())),
                _ => None,
            })
            .collect();
        for (index, entry) in turn.entries.iter().enumerate() {
            let Entry::Assistant { calls, .. } = entry else { continue };
            for call in calls {
                if call.name != "terminal" {
                    continue;
                }
                let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else { continue };
                let Some(command) = args["command"].as_str() else { continue };
                let Some(kind) = verification_kind(command) else { continue };
                let Some(raw) = results.get(call.id.as_str()) else { continue };
                let parsed = serde_json::from_str::<Value>(raw).ok();
                let Some(exit_code) = parsed.as_ref().and_then(|value| value["exit_code"].as_i64())
                else {
                    continue;
                };
                // Evidence only counts for the project it ran in: the
                // terminal result records its cwd, and it must be at or
                // under the requested root. Without a recorded cwd the
                // entry cannot be tied to this root and is skipped, so
                // project A's pass is never relabeled as project B's.
                let Some(recorded_cwd) = parsed.as_ref().and_then(|value| value["cwd"].as_str()) else {
                    continue;
                };
                let recorded_path = std::path::Path::new(recorded_cwd);
                let recorded_path = std::fs::canonicalize(recorded_path)
                    .unwrap_or_else(|_| recorded_path.to_path_buf());
                if !recorded_path.starts_with(root_path) {
                    continue;
                }
                let ended = turn
                    .message_times
                    .get(index + 1)
                    .copied()
                    .flatten()
                    .map(chrono::DateTime::from_timestamp_nanos);
                let output = parsed
                    .as_ref()
                    .and_then(|value| value["output"].as_str())
                    .unwrap_or(raw);
                // Keep the tail: failure lines live at the end of long output.
                let output_chars = output.chars().count();
                let output_summary: String = output
                    .chars()
                    .skip(output_chars.saturating_sub(2000))
                    .collect();
                let command = command.trim().to_owned();
                latest = Some((
                    json!({
                        "id": null,
                        "created_at": ended.map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                        "session_id": session_id,
                        "cwd": root,
                        "root": root,
                        "command": command,
                        "canonical_command": command,
                        "kind": kind,
                        "scope": verification_scope(&command),
                        "status": if exit_code == 0 { "passed" } else { "failed" },
                        "exit_code": exit_code,
                        "output_summary": output_summary,
                    }),
                    ended,
                ));
            }
        }
    }
    latest
}

/// The contract `verification` object from the gathered local signals.
fn verification_document(
    root: Option<PathBuf>,
    sid: Option<String>,
    turns: Result<Option<Vec<mercury_engine::Turn>>, anyhow::Error>,
    profile_root: PathBuf,
) -> Value {
    let unknown = || json!({"status": "unknown", "evidence": null});
    // A cwd inside a project verifies against the project root: walk up to
    // the nearest ancestor that is itself a code project.
    let root = root.and_then(|root| {
        root.ancestors()
            .find(|ancestor| is_code_project(ancestor))
            .map(std::path::Path::to_path_buf)
    });
    let Some(root) = root else {
        return json!({"verification": {"status": "not_applicable", "evidence": null}});
    };
    if turns.is_err() {
        return json!({"verification": unknown()});
    }
    let Ok(settings) = ProfileSettings::load(&profile_root) else {
        return json!({"verification": unknown()});
    };
    // Recorded writes from the checkpoint store are Mercury's changed-paths
    // signal; with checkpoints off they are unknown, reported as null. They
    // are only exposed with a viewable session: a member probing a bare cwd
    // must not learn another session's edit paths.
    let mut changed_paths = Value::Null;
    let mut last_edit: Option<chrono::DateTime<chrono::Utc>> = None;
    if sid.is_some()
        && settings.checkpoints_enabled
        && let Ok(store) = mercury_engine::checkpoint::Store::open(&profile_root, settings.checkpoint_max_snapshots)
        && let Ok(summaries) = store.list()
    {
        let mut paths: Vec<String> = Vec::new();
        for summary in summaries.iter().rev().filter(|summary| {
            summary.workspace == root
                || summary.workspace.canonicalize().is_ok_and(|path| path == root)
        }) {
            let path = summary.path.display().to_string();
            if !paths.contains(&path) {
                paths.push(path);
            }
            let edited = chrono::DateTime::parse_from_rfc3339(&summary.created_at)
                .map(|time| time.with_timezone(&chrono::Utc))
                .ok();
            last_edit = last_edit.max(edited);
        }
        changed_paths = json!(paths);
    }
    let evidence = turns
        .ok()
        .flatten()
        .as_deref()
        .and_then(|turns| sid.as_deref().and_then(|sid| verification_evidence(turns, sid, &root)));
    let (status, evidence) = match evidence {
        Some((evidence, ended)) => {
            let stale = last_edit.is_some_and(|edited| ended.is_some_and(|ended| edited > ended));
            let status = if stale { "stale" } else { evidence["status"].as_str().unwrap_or("unknown") };
            (status.to_owned(), evidence)
        }
        None => ("unverified".to_owned(), Value::Null),
    };
    json!({"verification": {
        "status": status,
        "evidence": evidence,
        "root": root.display().to_string(),
        "session_id": sid,
        "changed_paths": changed_paths,
    }})
}

/// Languages with a translation in the desktop app.
const LANGUAGES: &[(&str, &str)] = &[("en", "English")];

impl Shared {
    fn desktop(&self) -> bot_desktop::Desktop { bot_desktop::Desktop::new(self.library.root(), self.profile_name.clone()) }

    /// The profile an asset call names, and whether this authority serves only its own.
    /// A hosted authority answers for its own profile only, as `profiles.describe` does.
    fn profile_asset_scope(&self, params: &Value) -> std::result::Result<(String, bool), RpcError> {
        let requested = profile_asset_name(params)?;
        let hosted = !self.mount.is_empty();
        if hosted && requested != self.profile_name && requested != self.profile_id && requested != "current" {
            return Err(RpcError::new(4403, "permission_denied", "This authority serves only its own profile"));
        }
        Ok((requested, hosted))
    }

    /// What the free tier needs to know about this profile: a Nous sign-in, or another provider.
    fn free_tier_install(&self) -> free_tier::Install {
        let provider = self.provider();
        let portal = mercury_engine::portal::is_portal(&provider.base_url);
        free_tier::Install {
            signed_in: mercury_engine::portal::is_available(),
            provider_configured: !portal || !provider.api_key.is_empty(),
        }
    }
}

fn display_status(desktop: &bot_desktop::Desktop, private: bool) -> Value {
    let mut status = desktop.status();
    if !private {
        status.pid = None;
        status.display = None;
        status.socket = None;
    }
    let mut status = serde_json::to_value(status).unwrap_or_default();
    status["lease"] = bot_desktop::lease::public_view(&bot_desktop::lease::get(desktop.home()));
    status
}

#[cfg(unix)]
fn thumbnail(desktop: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { desktop.thumbnail() }
#[cfg(not(unix))]
fn thumbnail(_: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { Ok(None) }

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work).await.map_err(RpcError::internal)?.map_err(RpcError::internal)
}

// Native CLIProxyAPI loads read this same file on demand. Keep only the
// last reload's fingerprints for the per-profile change count.
fn dotenv_fingerprints(root: &Path) -> HashMap<String, ring::digest::Digest> {
    mercury_engine::shell::dotenv_values(root).into_iter()
        .filter(|(_, value)| !value.contains('\0'))
        .map(|(key, value)| (key, ring::digest::digest(&ring::digest::SHA256, value.as_bytes())))
        .collect()
}

fn plugin_records(root: &Path) -> Result<Vec<(plugins::Installed, plugins::ProvenanceStatus)>> {
    Ok(plugins::installed(root)?.into_iter().map(|plugin| {
        let status = plugins::provenance_status(root, &plugin);
        (plugin, status)
    }).collect())
}

pub(super) async fn model_choices(config: mercury_engine::Config) -> (Vec<String>, Option<String>) {
    match listed_models(config.clone(), false).await {
        Ok(models) => (models.into_iter().filter(|model| !model.group_only).map(|model| model.id).collect(), None),
        Err(error) => (vec![config.model], Some(format!("{error:#}"))),
    }
}

async fn listed_models(config: mercury_engine::Config, refresh: bool) -> Result<Vec<mercury_engine::models::Model>> {
    mercury_engine::models::list_catalog(config, refresh).await
}

fn epoch(stamp: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(stamp).map_or(0.0, |at| at.timestamp_millis() as f64 / 1000.0)
}

fn project(value: &mercury_library::Project) -> Value {
    let slug: String = value.name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    json!({"id":value.id, "slug":slug, "name":value.name, "primary_path":value.primary_path(), "archived":value.archived, "created_at":0,
        "folders": value.folder_list().iter().map(|folder| json!({"path": folder.path,
            "label": folder.label,
            "is_primary": folder.is_primary,
            "added_at": folder.added_at.as_deref().map(epoch).map(|seconds| seconds as i64),
        })).collect::<Vec<_>>()})
}

/// Rough tokens, as the engine counts them.
fn tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// Session/message counts in the last `days` days, as `insights.get` reports them.
fn insights_counts(library: &mercury_library::Library, days: u64) -> Result<(usize, usize)> {
    let since = (chrono::Utc::now() - chrono::Duration::days(days as i64)).timestamp() as f64;
    let recent: Vec<_> = library.sessions(None)?.into_iter().filter(|s| epoch(s.recency()) >= since).collect();
    // Only the messages sent in the period count, not every message of a chat that
    // was active in it.
    let messages: usize = recent.iter().filter_map(|s| {
        let (history, authority) = mercury_engine::read_conversation(&s.directory).ok()?;
        let sent = turn_times(authority.as_ref());
        Some(history.turns.iter().enumerate()
            // A turn saved without its time is no older than its chat.
            .filter(|(index, _)| sent.get(index).copied().unwrap_or_else(|| epoch(&s.created_at)) >= since)
            .map(|(_, turn)| 1 + turn.entries.len()).sum::<usize>())
    }).sum();
    Ok((recent.len(), messages))
}

fn grouped_count(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// One contract `UsageBar` over an activity count. Mercury holds no dollar
/// account, so magnitudes are counts labelled as such, spent is zero and the
/// bar renders full (zero counts render empty), mirroring upstream bars.
fn usage_bar(kind: &str, count: usize, singular: &str, plural: &str) -> Value {
    let display = |value: usize| format!("{} {}", grouped_count(value), if value == 1 { singular } else { plural });
    json!({"kind":kind,"remaining_display":display(count),"total_display":display(count),
        "spent_display":display(0),
        "pct_used":(kind == "plan" && count > 0).then_some(0),
        "fill_fraction":if count > 0 { 1.0 } else { 0.0 }})
}

/// Contract `UsageModel` over the `insights.get` window counts: no plan or
/// dollar balance exists locally, so status is `free` and dollar fields are null.
fn usage_bars_model(sessions: usize, messages: usize) -> Value {
    json!({"ok":true,"available":true,"status":"free","plan_name":null,"renews_at":null,"renews_display":null,
        "subscription_remaining_display":null,"topup_remaining_display":null,"total_spendable_display":null,
        "has_topup":false,
        "plan_bar":usage_bar("plan", sessions, "session", "sessions"),
        "topup_bar":usage_bar("topup", messages, "message", "messages")})
}

/// Profile asset extensions and their media types, in upstream lookup order.
/// The declared type is never trusted: uploads are sniffed by magic bytes.
const PROFILE_ASSET_EXTS: &[(&str, &str)] = &[("png", "image/png"), ("jpg", "image/jpeg"), ("webp", "image/webp")];
const PROFILE_ASSET_MAX: usize = 2_000_000;

/// The profile an asset call names. Upstream resolves it from `name` alone;
/// `profile` is the dispatch routing label, already checked against this gateway.
fn profile_asset_name(params: &Value) -> std::result::Result<String, RpcError> {
    let requested = optional_string(params, "name")?;
    let requested = requested.map(str::trim).filter(|name| !name.is_empty())
        .ok_or_else(|| RpcError::invalid("name required"))?;
    Ok(requested.to_owned())
}

/// The only supported asset. Anything else, traversal included, names no file.
fn profile_asset(params: &Value) -> std::result::Result<String, RpcError> {
    let asset = optional_string(params, "asset")?
        .map(|asset| asset.trim().to_lowercase()).filter(|asset| !asset.is_empty())
        .unwrap_or_else(|| "avatar".to_owned());
    if asset != "avatar" {
        return Err(RpcError::invalid(format!("unknown asset '{asset}' (supported: avatar)")));
    }
    Ok(asset)
}

/// Upstream's truthy coercion for `clear`: a boolean, a truthy string, or a nonzero number.
fn profile_asset_clear(params: &Value) -> bool {
    match params.get("clear") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

/// The stored extension for image bytes, sniffed the way upstream sniffs them.
fn sniff_profile_asset(blob: &[u8]) -> Option<&'static str> {
    if blob.len() >= 8 && blob[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        Some("png")
    } else if blob.len() >= 3 && blob[..3] == [0xff, 0xd8, 0xff] {
        Some("jpg")
    } else if blob.len() >= 12 && blob[..4] == *b"RIFF" && blob[8..12] == *b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// Decode a `set_asset` payload: a PNG/JPEG/WebP data URL or bare base64, at most 2MB.
fn profile_asset_blob(params: &Value) -> std::result::Result<(Vec<u8>, &'static str), RpcError> {
    let data = optional_string(params, "data")?.filter(|data| !data.is_empty())
        .ok_or_else(|| RpcError::invalid("data required (data URL or base64)"))?;
    let payload = match data.strip_prefix("data:") {
        Some(rest) => match rest.split_once(',') {
            Some((header, payload)) if matches!(header, "image/png;base64" | "image/jpeg;base64" | "image/webp;base64") => payload,
            _ => data,
        },
        None => data,
    };
    let blob = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, payload)
        .map_err(|_| RpcError::invalid("data is not valid base64"))?;
    if blob.len() > PROFILE_ASSET_MAX {
        return Err(RpcError::invalid(format!("asset too large ({} bytes; max 2MB)", blob.len())));
    }
    let ext = sniff_profile_asset(&blob)
        .ok_or_else(|| RpcError::invalid("unsupported image format (PNG/JPEG/WebP only)"))?;
    Ok((blob, ext))
}

/// Spawn-tree snapshot index file, appended one JSON entry per save as upstream does.
const SPAWN_TREE_INDEX: &str = "_index.jsonl";

/// The per-session snapshot directory name: upstream keeps alphanumerics, `-` and
/// `_` and replaces everything else, so a session id can never escape the root.
fn spawn_tree_session_dir(session_id: &str) -> String {
    let effective = if session_id.is_empty() { "default" } else { session_id };
    let sanitized: String = effective
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if sanitized.is_empty() { "unknown".to_owned() } else { sanitized }
}

/// A spawn-tree numeric parameter. Upstream coerces with `float()`, so a numeric
/// string counts; anything else names no number.
fn spawn_tree_number(params: &Value, name: &str) -> std::result::Result<Option<f64>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::invalid(format!("{name} must be a number"))),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::invalid(format!("{name} must be a number"))),
        Some(_) => Err(RpcError::invalid(format!("{name} must be a number"))),
    }
}

/// Upstream slices with `int(params.get("limit") or 50)`: missing, null and zero
/// all mean 50, and a fractional limit truncates.
fn spawn_tree_limit(params: &Value) -> std::result::Result<usize, RpcError> {
    match spawn_tree_number(params, "limit")? {
        None => Ok(50),
        Some(value) if value == 0.0 => Ok(50),
        Some(value) if value > 0.0 => Ok(value as usize),
        Some(_) => Err(RpcError::invalid("limit must be a positive integer")),
    }
}

/// Append one index row. The index is only a cache, so upstream never lets a
/// failed append block the save itself.
fn append_spawn_tree_index(dir: &Path, entry: &Value) {
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(SPAWN_TREE_INDEX))
        .and_then(|mut file| writeln!(file, "{entry}"));
}

fn read_spawn_tree_index(dir: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(dir.join(SPAWN_TREE_INDEX)) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            (!line.is_empty())
                .then(|| serde_json::from_str::<Value>(line).ok())
                .flatten()
                .filter(|value| value.is_object())
        })
        .collect()
}

/// One index-shaped row for a snapshot written before indexes existed. A file
/// that is not a JSON object degrades to the stat-based fallback upstream adds.
fn legacy_spawn_tree_entry(path: &Path, session_dir_name: &str) -> Option<Value> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let mtime = modified
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    let raw = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    Some(json!({
        "path": path.display().to_string(),
        "session_id": raw["session_id"].as_str().filter(|id| !id.is_empty()).unwrap_or(session_dir_name),
        "finished_at": raw["finished_at"].as_f64().filter(|value| *value != 0.0).unwrap_or(mtime),
        "started_at": raw["started_at"].as_f64(),
        "label": raw["label"].as_str().unwrap_or_default(),
        "count": raw["subagents"].as_array().map_or(0, Vec::len),
    }))
}

fn legacy_spawn_tree_entries(dir: &Path) -> Vec<Value> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let dir_name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut files: Vec<PathBuf> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().is_some_and(|ext| ext == "json")
                && path.file_name().is_some_and(|name| name != SPAWN_TREE_INDEX)
        })
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|path| legacy_spawn_tree_entry(path, &dir_name))
        .collect()
}

/// Index rows whose snapshot still exists, or a legacy scan when no index was
/// ever written for the session, mirroring upstream `spawn_tree.list`.
fn spawn_tree_entries(dir: &Path) -> Vec<Value> {
    let indexed = read_spawn_tree_index(dir);
    if indexed.is_empty() {
        return legacy_spawn_tree_entries(dir);
    }
    indexed
        .into_iter()
        .filter(|entry| {
            entry["path"]
                .as_str()
                .is_some_and(|path| Path::new(path).exists())
        })
        .collect()
}

fn list_spawn_trees(
    root: &Path,
    session_id: &str,
    cross_session: bool,
    limit: usize,
) -> Value {
    let mut dirs = Vec::new();
    if cross_session {
        if let Ok(read) = fs::read_dir(root) {
            dirs.extend(
                read.filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir()),
            );
            dirs.sort();
        }
    } else {
        dirs.push(root.join(spawn_tree_session_dir(session_id)));
    }
    let mut entries: Vec<Value> = dirs.iter().flat_map(|dir| spawn_tree_entries(dir)).collect();
    let finished = |entry: &Value| entry["finished_at"].as_f64().unwrap_or(0.0);
    entries.sort_by(|left, right| {
        finished(right)
            .partial_cmp(&finished(left))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    entries.truncate(limit);
    json!({"entries": entries})
}

fn save_spawn_tree(
    root: &Path,
    session_id: &str,
    subagents: Value,
    started_at: Option<f64>,
    finished_at: f64,
    label: &str,
) -> Result<Value> {
    let attempt = || -> Result<Value> {
        let count = subagents.as_array().map_or(0, Vec::len);
        let dir = root.join(spawn_tree_session_dir(session_id));
        fs::create_dir_all(&dir)?;
        let stamp = chrono::DateTime::from_timestamp(finished_at as i64, 0)
            .ok_or_else(|| anyhow::anyhow!("finished_at out of range"))?
            .format("%Y%m%dT%H%M%S")
            .to_string();
        // Unique filename per save: second-granularity stamps would silently
        // overwrite a snapshot saved in the same second (and its index row
        // would then point at the replacement). Millis from finished_at plus
        // a process-unique counter keep saves distinct; the temp name gets
        // the same unique suffix so concurrent saves never share it.
        static SAVE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let millis = (finished_at.fract().abs() * 1000.0) as u64;
        let unique = format!(
            "{stamp}-{millis:03}-{}-{}",
            std::process::id(),
            SAVE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let path = dir.join(format!("{unique}.json"));
        let snapshot = json!({
            "session_id": session_id,
            "started_at": started_at,
            "finished_at": finished_at,
            "label": label,
            "subagents": subagents,
        });
        let tmp = dir.join(format!("{unique}.json.tmp"));
        fs::write(&tmp, serde_json::to_string(&snapshot)?)?;
        fs::rename(&tmp, &path)?;
        append_spawn_tree_index(
            &dir,
            &json!({
                "path": path.display().to_string(),
                "session_id": session_id,
                "started_at": started_at,
                "finished_at": finished_at,
                "label": label,
                "count": count,
            }),
        );
        Ok(json!({"path": path.display().to_string(), "session_id": session_id}))
    };
    attempt().map_err(|error| anyhow::anyhow!("spawn_tree.save failed: {error:#}"))
}

fn load_spawn_tree(root: &Path, raw_path: &str) -> std::result::Result<Value, RpcError> {
    let failed = |error: String| RpcError::internal(format!("spawn_tree.load failed: {error}"));
    fs::create_dir_all(root).map_err(|error| failed(error.to_string()))?;
    let root = fs::canonicalize(root).map_err(|error| failed(error.to_string()))?;
    let outside = || {
        RpcError::new(
            4030,
            "path_outside_spawn_trees_root",
            format!("path outside spawn-trees root: {raw_path}"),
        )
    };
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        std::env::current_dir()
            .map_err(|error| failed(error.to_string()))?
            .join(raw_path)
    };
    let resolved = match fs::canonicalize(&candidate) {
        Ok(resolved) => {
            if !resolved.starts_with(&root) {
                return Err(outside());
            }
            resolved
        }
        Err(_) => {
            // A missing file cannot leak through a symlink, so the lexical
            // check decides here and the read below reports the miss.
            let absolute = std::path::absolute(&candidate)
                .map_err(|error| failed(error.to_string()))?;
            if !absolute.starts_with(&root) {
                return Err(outside());
            }
            candidate
        }
    };
    let text = fs::read_to_string(&resolved).map_err(|error| failed(error.to_string()))?;
    let payload: Value =
        serde_json::from_str(&text).map_err(|error| failed(error.to_string()))?;
    if !payload.is_object() {
        return Err(failed("snapshot is not a JSON object".to_owned()));
    }
    Ok(payload)
}

/// The home a profile asset lives in. A hosted authority serves only its own profile.
fn profile_asset_home(library: &Library, hosted: bool, requested: &str) -> Result<PathBuf> {
    if hosted {
        return Ok(library.root().to_owned());
    }
    let registry = library.registry()?;
    let home = registry.profile_path(requested)?;
    ensure!(home.is_dir(), "No such profile");
    Ok(home)
}

// --- Bot-relay mailbox doors (upstream `tui_gateway/methods_bot_relay.py`, `bots/relay.py`) ---
// Mercury subset: durable file plumbing only. No target authority is dialled, so
// `bot_relay.deliver` queues an inbox envelope plus a sender receipt and answers
// `queued`; it never claims the target agent ran. `bot_relay.cancel` withdraws
// a queued delivery (claimed receipts only note `cancel_pending`), and
// `bot_relay.settle` finalizes a still-queued receipt as never sent; both run
// through the engine's shared bot_relay store. The relay doors stay off
// PRIVATE (upstream's Desktop calls them over ordinary connections, and
// server.py keeps them off the RPC reader alike) and Teams classification
// keeps members out entirely (`teams/actions.rs`: UnscopedProfile). The
// profile_method canonical gate still applies, as for every profile method.
// Divergences from upstream, kept honest: the roster file is
// `remote_roster.json` (upstream: `roster.json`), roster rows must supply
// handle (upstream derives a missing one), claimed envelopes are not
// replayed, and no sender stamp is re-qualified.

/// Upstream default `bot_mode.envelope_ttl_seconds`; Mercury reads no bot-mode config.
const BOT_ENVELOPE_TTL_SECONDS: f64 = 900.0;
/// How long a failed sender receipt stays listed (upstream `FAILED_VISIBLE_SECONDS`).
const BOT_FAILED_VISIBLE_SECONDS: f64 = 24.0 * 3600.0;

fn bot_handle_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64
        && value.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn bot_delivery_id_valid(value: &str) -> bool {
    (32..=64).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reply ids name one file under `replies/`; a single safe segment is enough
/// (upstream insists on 32 lowercase hex — Mercury envelope ids from
/// `bot_relay.deliver` already are, and seeded outbox mail may not be).
fn bot_reply_id_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.starts_with('.') && !value.contains("..")
        && !value.chars().any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

/// Install root shared by every profile: the parent of `profiles/` when this
/// gateway's home is a named profile folder, else the home itself.
fn bot_relay_root(library_root: &Path) -> PathBuf {
    if library_root.parent().is_some_and(|parent| parent.file_name().is_some_and(|name| name == "profiles")) {
        library_root.parent().and_then(|parent| parent.parent()).map(Path::to_path_buf)
            .unwrap_or_else(|| library_root.to_path_buf())
    } else {
        library_root.to_path_buf()
    }
}

fn bot_relay_dirs(relay_root: &Path) -> Result<PathBuf> {
    let base = relay_root.join("bot_relay");
    for sub in ["outbox", "claimed", "replies"] {
        fs::create_dir_all(base.join(sub))?;
    }
    Ok(base)
}

fn bot_atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(path))?;
    serde_json::to_writer(file.as_file(), value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn bot_read_json_file(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

fn bot_mtime_epoch(path: &Path) -> f64 {
    path.metadata().and_then(|meta| meta.modified()).ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |dur| dur.as_secs_f64())
}

/// First settled reply stands (upstream `write_reply` idempotency). The file
/// format lives in the engine's shared bot_relay store.
fn bot_write_reply(base: &Path, envelope_id: &str, reply: &str, error: &str, reason: &str) -> Result<()> {
    if !bot_reply_id_valid(envelope_id) {
        anyhow::bail!("invalid envelope id: {envelope_id:?}");
    }
    mercury_engine::bot_relay::write_reply(base, envelope_id, reply, error, reason)
}

fn bot_normalize_roster_row(row: &Value) -> Option<Value> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::trim);
    let profile = text("profile")?;
    let connection_id = text("connection_id")?;
    let handle = text("handle").map(|value| value.trim_start_matches('@')).unwrap_or("");
    if !bot_handle_valid(profile) || !bot_handle_valid(handle) || !bot_handle_valid(connection_id) {
        return None;
    }
    let clipped = |key: &str, max: usize| text(key).unwrap_or("").chars().take(max).collect::<String>();
    let description = text("description").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
        .chars().take(160).collect::<String>();
    let mut out = json!({"profile":profile,"handle":handle,"connection_id":connection_id,
        "connection_label":clipped("connection_label", 80),"title":clipped("title", 120),"description":description});
    if let Some(online) = row.get("online").and_then(Value::as_bool) {
        out["online"] = json!(online);
    }
    Some(out)
}

fn bot_sync_roster(relay_root: &Path, agents: &[Value]) -> Result<usize> {
    let base = bot_relay_dirs(relay_root)?;
    let mut by_key: std::collections::BTreeMap<(String, String), Value> = std::collections::BTreeMap::new();
    for row in agents.iter().filter_map(bot_normalize_roster_row) {
        let key = (row["connection_id"].as_str().unwrap_or_default().to_owned(),
            row["profile"].as_str().unwrap_or_default().to_owned());
        by_key.entry(key).or_insert(row);
    }
    let cleaned: Vec<Value> = by_key.into_values().collect();
    let count = cleaned.len();
    bot_atomic_write_json(&base.join("remote_roster.json"),
        &json!({"updated_at":chrono::Utc::now().timestamp(),"agents":cleaned}))?;
    Ok(count)
}

fn bot_drain_outbox(relay_root: &Path) -> Result<Vec<Value>> {
    let base = bot_relay_dirs(relay_root)?;
    let now = chrono::Utc::now().timestamp() as f64;
    let mut paths: Vec<PathBuf> = fs::read_dir(base.join("outbox"))?.flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json")).collect();
    paths.sort_by(|a, b| bot_mtime_epoch(a).partial_cmp(&bot_mtime_epoch(b)).unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.file_name().unwrap_or_default().cmp(b.file_name().unwrap_or_default())));
    let mut out = Vec::new();
    for path in paths {
        // TTL expiry mirrors `claim_pending_envelopes`: an unreadable envelope
        // falls through to the claim instead of expiring.
        if let Some(env) = bot_read_json_file(&path).filter(|value| value.is_object()) {
            let created = env["created_at"].as_f64().filter(|value| *value > 0.0)
                .unwrap_or_else(|| bot_mtime_epoch(&path));
            if now - created > BOT_ENVELOPE_TTL_SECONDS {
                let _ = bot_write_reply(&base, env["id"].as_str().unwrap_or(""), "", &format!(
                    "queued message to @{} on {} expired after {}s waiting for the Desktop to drain it — it was NOT delivered. Resend once the Desktop reconnects.",
                    env["target_handle"].as_str().unwrap_or("?"), env["target_connection"].as_str().unwrap_or("?"),
                    BOT_ENVELOPE_TTL_SECONDS as i64), "queued_expired");
                let _ = fs::remove_file(&path);
                continue;
            }
        }
        let Some(file_name) = path.file_name() else { continue };
        let claimed = base.join("claimed").join(file_name);
        // Atomic claim: upstream renames before parsing, so an unparseable
        // file lands in claimed/ and is dropped from this drain, never returned.
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        if let Some(env) = bot_read_json_file(&claimed).filter(|value| value.is_object()) {
            out.push(env);
        }
    }
    Ok(out)
}

/// (name, home, is_default) for every local profile, default included.
fn bot_profiles(library: &Library) -> Result<Vec<(String, PathBuf, bool)>> {
    Ok(library.registry()?.profiles()?.into_iter().map(|profile| (profile.name, profile.path, profile.is_default)).collect())
}

fn bot_profile_handle(name: &str, names: &[String]) -> String {
    if name == "default" && !names.iter().any(|candidate| candidate == "hermes") {
        "hermes".to_owned()
    } else {
        name.to_owned()
    }
}

fn bot_resolve_profile<'a>(profiles: &'a [(String, PathBuf, bool)], requested: &str) -> Option<&'a (String, PathBuf, bool)> {
    let wanted = if requested.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|profile| profile.0 == "hermes") {
        "default"
    } else {
        requested
    };
    profiles.iter().find(|profile| profile.0 == wanted)
        .or_else(|| profiles.iter().find(|profile| profile.0.eq_ignore_ascii_case(wanted)))
}

/// The sender stamp stripped and the body collapsed, as upstream `_preview` does.
fn bot_preview(message: &str) -> String {
    let text = match message.split_once("): ") {
        Some((head, body)) if head.starts_with("Message from ") => body,
        _ => message,
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 140 {
        format!("{}…", collapsed.chars().take(139).collect::<String>())
    } else {
        collapsed
    }
}

/// Shape a stored receipt as the contract's `BotRelayDeliverResult` (the
/// `bot_relay.deliver`/`bot_relay.settle` answer): identity plus whatever
/// terminal fields the receipt carries. No admission exists in Mercury.
fn bot_delivery_result(receipt: &Value, home: &Path, id: &str) -> Value {
    let mut out = json!({"status":receipt["status"].as_str().unwrap_or(""),
        "delivery_id":id,"profile_home":home.to_string_lossy(),
        "session_id":receipt["session_id"].as_str().unwrap_or(""),
        "admission_id":receipt["admission_id"].clone(),
        "message":receipt["message"].as_str().unwrap_or("")});
    if receipt["refused"].as_bool() == Some(true) {
        out["refused"] = json!(true);
    }
    for key in ["reply", "error", "reason"] {
        if let Some(value) = receipt.get(key).filter(|value| !value.is_null()) {
            out[key] = value.clone();
        }
    }
    out
}

/// The `bot:<sender>` a cancel caller claims to be: `author_id` verbatim
/// (a bare profile name reads as its bot id), else `from_profile` with the
/// `hermes` default alias resolved as `bot_relay.deliver` resolves it.
fn bot_expected_author(params: &Value, profiles: &[(String, PathBuf, bool)]) -> std::result::Result<Option<String>, RpcError> {
    if let Some(author) = optional_string(params, "author_id")?.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(Some(author.strip_prefix("bot:").map_or_else(
            || format!("bot:{author}"), |sender| format!("bot:{sender}"))));
    }
    let from = optional_string(params, "from_profile")?.map(str::trim).filter(|value| !value.is_empty() && bot_handle_valid(value));
    Ok(from.map(|value| {
        let sender = if value.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|resolved| resolved.0 == "hermes") {
            "default"
        } else {
            value
        };
        format!("bot:{sender}")
    }))
}

/// The delivery id both cancel and settle name (`id`, `delivery_id` alias),
/// validated like `bot_relay.deliver`'s.
fn bot_requested_delivery_id(params: &Value) -> std::result::Result<String, RpcError> {
    let id = [optional_string(params, "id")?, optional_string(params, "delivery_id")?]
        .into_iter().flatten().map(str::trim).find(|value| !value.is_empty())
        .ok_or_else(|| RpcError::new(4090, "invalid_params", "delivery id required"))?
        .to_owned();
    if !bot_delivery_id_valid(&id) {
        return Err(RpcError::new(4090, "invalid_params", "delivery id must be 32 to 64 lowercase hex characters"));
    }
    Ok(id)
}

/// `profile` on cancel/settle names the target home the receipt lives under
/// (upstream's authority selector); absent scopes the search install-wide.
fn bot_relay_scope(params: &Value, profiles: &[(String, PathBuf, bool)]) -> std::result::Result<Option<String>, RpcError> {
    match optional_string(params, "profile")?.map(str::trim).filter(|value| !value.is_empty()) {
        Some(requested) => bot_resolve_profile(profiles, requested)
            .map(|resolved| Some(resolved.0.clone()))
            .ok_or_else(|| RpcError::new(4092, "unknown_profile", format!("no profile '{requested}' on this gateway"))),
        None => Ok(None),
    }
}

fn bot_write_delivery(target_home: &Path, target_name: &str, target_handle: &str,
                      sender: Option<&str>, id: &str, message: &str, params: &Value) -> Result<()> {
    // Forwarded params ride verbatim (from_* stay attribution fields); the
    // profile is re-stamped with the resolved folder id. No author is minted
    // unless params carry one: Mercury derives no authenticated sender
    // identity for relay callers. The envelope+receipt format is shared with
    // the engine's message_agent tool via mercury_engine::bot_relay.
    mercury_engine::bot_relay::write_delivery(target_home, target_name, target_handle, sender, id, message, params)
}

fn bot_list_sender_deliveries(profiles: &[(String, PathBuf, bool)], sender: &str) -> Vec<Value> {
    let now = chrono::Utc::now().timestamp() as f64;
    let author_id = format!("bot:{sender}");
    let names: Vec<String> = profiles.iter().map(|profile| profile.0.clone()).collect();
    let mut rows = Vec::new();
    for (name, home, _) in profiles.iter().filter(|profile| profile.0 != sender) {
        let dir = home.join("runtime").join("bot_live_delivery");
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let Some(record) = bot_read_json_file(&path).filter(|value| value.is_object()) else { continue };
            let status = record["status"].as_str().unwrap_or("");
            let failed = matches!(status, "failed" | "cancelled" | "ambiguous");
            if !failed && !matches!(status, "queued" | "claimed" | "canonical") {
                continue;
            }
            if record["author"].get("id").and_then(Value::as_str) != Some(author_id.as_str()) {
                continue;
            }
            let since = bot_mtime_epoch(&path);
            if failed && now - since > BOT_FAILED_VISIBLE_SECONDS {
                continue;
            }
            // Mercury keeps no admission store to join against, so a pending
            // receipt reads queued/claimed from its own status alone; the
            // upstream `waiting_on_you` state needs the target's live owner.
            let state = if failed { "failed" } else if status == "claimed" { "claimed" } else { "queued" };
            let mut row = json!({"delivery_id":path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default(),
                "target":name,"target_handle":bot_profile_handle(name, &names),"state":state,"since":since,
                "preview":bot_preview(record["message"].as_str().unwrap_or(""))});
            if failed {
                let reason = if status == "ambiguous" {
                    "unknown_outcome".to_owned()
                } else if status == "cancelled" {
                    record["reason"].as_str().filter(|value| !value.is_empty()).unwrap_or("cancelled").to_owned()
                } else {
                    record["reason"].as_str().filter(|value| !value.is_empty()).unwrap_or("unknown").to_owned()
                };
                row["reason"] = json!(reason);
                if let Some(error) = record["error"].as_str().filter(|value| !value.is_empty()) {
                    row["error"] = json!(error.chars().take(500).collect::<String>());
                }
            }
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| b["since"].as_f64().partial_cmp(&a["since"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    rows
}

/// Pin a profile's model where `profiles.list` and `profiles.describe` read it back:
/// the `model` key of its `desktop-preferences.json`, other keys preserved.
fn pin_profile_model(home: &Path, model: &str) -> Result<()> {
    use std::io::Write as _;
    let path = home.join("desktop-preferences.json");
    let mut prefs: Value = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_else(|| json!({}));
    let fields = prefs.as_object_mut().ok_or_else(|| anyhow::anyhow!("Invalid desktop preferences"))?;
    fields.insert("model".to_owned(), json!(model));
    let mut file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer_pretty(file.as_file(), &prefs)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Delete every stored file for an asset; one canonical file per asset. Returns how many existed.
fn unlink_profile_assets(dir: &Path, asset: &str) -> Result<usize> {
    let mut removed = 0;
    for (ext, _) in PROFILE_ASSET_EXTS {
        let target = dir.join(format!("{asset}.{ext}"));
        if target.is_file() {
            fs::remove_file(&target)?;
            removed += 1;
        }
    }
    Ok(removed)
}

mod cache_maintenance;
mod btw;
mod connectors;
mod delegation;
mod dispatch;
mod mcp;
mod external_routine;
mod images;
pub(crate) const PDF_MAX_BYTES: u64 = 50 * 1024 * 1024;
// Leave room for base64 expansion and the request envelope in a 6 MiB WebSocket frame.
pub(crate) const PDF_INLINE_MAX_BYTES: usize = 4 * 1024 * 1024;
mod model;
mod native_cron;
mod plugins_catalog;
mod plugins_manage;
mod projects;
mod session_undo;
mod small_verbs;
mod stored_sessions;
mod terminal;
mod workspace_move;

#[cfg(test)]
use small_verbs::{
    apple_languages_first, locale_conf_value, machine_facts_cached, meminfo_ram_gb, proc_field,
    project_facts_for, project_root_for, run_probe_with_timeout, MACHINE_FACTS_TTL,
};

/// One `cron.manage` list row, shared with the native cron methods.
pub(super) fn cron_job_row(job: &cron::Job) -> Value {
    json!({"job_id":job.id,"name":job.name,"prompt_preview":job.prompt.chars().take(120).collect::<String>(),"model":job.model,"provider":job.provider,
        "schedule":job.draft().schedule,"repeat":job.repeat.times,"deliver":job.deliver,"next_run_at":job.next_run_at,"last_run_at":job.last_run_at,
        "last_status":job.last_status,"last_error":job.last_error,"enabled":job.enabled,"state":job.state,"paused_at":job.paused_at,"workdir":job.workdir,
        "timezone":job.timezone(), "definition_revision":job.definition_revision,
        "import_review_pending":job.import_review_pending(), "script":job.draft().script})
}

mod import_review;

fn cron_run_status(run: &cron::Run) -> Value {
    serde_json::to_value(&run.status).unwrap_or(Value::Null)
}

/// Upstream admission vocabulary for a Mercury run: claimed is queued, running is
/// started, everything else is terminal.
fn cron_admission_status(status: &cron::RunStatus) -> &'static str {
    match status {
        cron::RunStatus::Claimed => "queued",
        cron::RunStatus::Running => "started",
        _ => "terminal",
    }
}

fn cron_run_row(run: &cron::Run) -> Value {
    json!({"run_id":run.id,"id":run.id,"job_id":run.job_id,"status":cron_run_status(run),
        "admission_status":cron_admission_status(&run.status),"claimed_at":run.claimed_at,
        "started_at":run.started_at,"finished_at":run.finished_at,"scheduled_instant":run.scheduled_instant,
        "manual":run.manual,"output":run.output,"error":run.error,"cancel_requested":run.cancel_requested,
        "session_id":run.gateway_session,"routine_session_id":run.gateway_routine_session,
        "request_id":run.gateway_request_id,"delivery":run.delivery})
}

/// The upstream `run_job` tuple once terminal: `[ok, "", text, error]`.
fn cron_upstream_result(run: &cron::Run) -> Value {
    match &run.status {
        cron::RunStatus::Completed => json!([true, "", run.output, ""]),
        cron::RunStatus::Failed => json!([false, "", "", run.error.clone().unwrap_or_default()]),
        cron::RunStatus::Cancelled => json!([false, "", "", "cancelled"]),
        cron::RunStatus::Interrupted => json!([false, "", "", "interrupted"]),
        cron::RunStatus::Skipped => json!([false, "", "", "skipped"]),
        cron::RunStatus::Claimed | cron::RunStatus::Running => Value::Null,
    }
}

/// The upstream `CronStatusResult` shape for one run, with Mercury's job and run
/// rows alongside (the shape allows extra properties).
fn cron_status_shape(run: &cron::Run, job: Option<&cron::Job>) -> Value {
    json!({"status":cron_admission_status(&run.status),"result":cron_upstream_result(run),
        "job_flags":{}, "progress_at":null, "job":job.map(cron_job_row),
        "job_id":run.job_id,"run_id":run.id,"session_id":run.gateway_session,
        "admission_id":run.id,"run":cron_run_row(run)})
}

fn cron_rpc_error(error: anyhow::Error) -> RpcError {
    let message = error.to_string();
    if message.contains("not found") || message.contains("No such job") || message.contains("Run no longer exists") {
        RpcError::new(4004, "not_found", message)
    } else if message.contains("Invalid trigger identity") || message.contains("already has a running occurrence") {
        RpcError::invalid(message)
    } else {
        RpcError::internal(message)
    }
}

/// An ID names one job; a name shared by several is refused rather than guessed,
/// exactly as `cron.manage` resolves `name`.
fn cron_find_job(store: &cron::Store, wanted: &str) -> anyhow::Result<cron::Job> {
    let jobs = store.jobs()?;
    if let Some(job) = jobs.iter().find(|job| job.id == wanted) {
        return Ok(job.clone());
    }
    let named: Vec<_> = jobs.iter().filter(|job| job.name == wanted).collect();
    match named.as_slice() {
        [job] => Ok((*job).clone()),
        [] => anyhow::bail!("No such job"),
        named => anyhow::bail!("Several jobs are named {wanted}; use one of their IDs: {}",
            named.iter().map(|job| job.id.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

fn cron_admission(store: &cron::Store, admission_id: &str) -> anyhow::Result<Option<(cron::Run, Option<cron::Job>)>> {
    let Some(run) = store.all_runs()?.into_iter().find(|run| run.id == admission_id) else {
        return Ok(None);
    };
    let job = match run.gateway_job.as_ref().map(|job| (**job).clone()) {
        Some(job) => Some(job),
        None => store.jobs()?.into_iter().find(|job| job.id == run.job_id),
    };
    Ok(Some((run, job)))
}

/// The profile setting a `tools.configure` name toggles: the local toolsets
/// advertised by `tools.list`, or one registered tool in the same group
/// `ProfileSettings::tool_enabled` gates it with.
fn tool_setting_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "file" | "list_directory" | "read_file" | "write_file" | "patch" | "search_files"
        | "read_channel_attachment" => "file_tools",
        "terminal" | "process_manage" => "terminal_tools",
        "skills" | "skills_list" | "skill_view" | "skill_manage" => "skill_tools",
        "memory" | "memory_query" | "refine_query" | "traverse_graph" | "archive_search"
        | "archive_read" | "echo_read" | "create_memory" | "memory_context_retrieval"
        | "memory_read" | "memory_traverse" | "list_pins" | "pin_anchor" | "modify_anchor"
        | "delete_anchor" => "memory_tool",
        "web" | "web_search" | "web_extract" => "web_tools",
        "media" | "vision_analyze" | "image_generate" | "text_to_speech" => "media_tools",
        "get_current_time" => "clock_tools",
        _ => return None,
    })
}

fn toolsets(settings: &ProfileSettings) -> Vec<Value> {
    let groups: [(&str, &str, &[&str]); 6] = [
        ("file", "Read and change files in the project folder", &["list_directory", "read_file", "write_file", "patch", "search_files"]),
        ("terminal", "Run commands", &["terminal", "process_manage"]),
        ("skills", "Read skills and propose managed changes", &["skills_list", "skill_view", "skill_manage"]),
        ("memory", "Remember across conversations", &["memory"]),
        ("web", "Search and read public web pages", &["web_search", "web_extract"]),
        ("media", "Analyze images and PDFs, generate images and speak text", &["vision_analyze", "image_generate", "text_to_speech"]),
    ];
    let groups = groups.iter().map(|(name, description, names)| json!({"name":name,"description":description,"tool_count":names.len(),
        "enabled":settings.tool_enabled(names[0]),"tools":names}));
    #[cfg(feature = "warlock")]
    let groups = groups.chain(std::iter::once({
        let names = mercury_engine::warlock_tool_specs()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        json!({"name":"warlock","description":"Index and investigate the project with Warlock",
            "tool_count":names.len(),"enabled":settings.warlock_available(),"tools":names})
    }));
    groups.collect()
}

/// Upstream `tools.show` shortens each description to its first sentence.
fn shown_description(description: &str) -> String {
    let line = description.lines().next().unwrap_or_default();
    match line.find(". ") {
        Some(end) => line[..=end].to_owned(),
        None => line.to_owned(),
    }
}

/// The `/tools` listing grouped by toolset, with each tool's parameters and
/// profile-enabled flag. A wanted name narrows the listing to that one tool.
fn tool_show(settings: &ProfileSettings, routes: &std::collections::HashMap<&str, Value>, wanted: Option<&str>) -> std::result::Result<Value, RpcError> {
    let mut section_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for toolset in toolsets(settings) {
        let section = toolset["name"].as_str().unwrap_or_default().to_owned();
        for name in toolset["tools"].as_array().into_iter().flatten() {
            if let Some(name) = name.as_str() {
                section_of.insert(name.to_owned(), section.clone());
            }
        }
    }
    let row = |function: &Value| {
        let name = function["name"].as_str().unwrap_or_default();
        let mut row = json!({"name":name,"description":shown_description(function["description"].as_str().unwrap_or_default()),
            "parameters":function["parameters"],"enabled":settings.tool_enabled(name)});
        if let Some(route) = routes.get(name) {
            row["route"] = route.clone();
        }
        row
    };
    let section = |name: &str| section_of.get(name).cloned().unwrap_or_else(|| "unknown".to_owned());
    let mut sections: std::collections::BTreeMap<String, Vec<Value>> = std::collections::BTreeMap::new();
    let mut total = 0;
    if let Some(name) = wanted {
        let Some(function) = tools::builtin_tool_spec(name) else {
            return Err(RpcError::new(4004, "not_found", format!("Unknown tool: {name}")));
        };
        sections.entry(section(name)).or_default().push(row(&function));
        total = 1;
    } else {
        for spec in tools::builtin_tool_specs() {
            let function = &spec["function"];
            let name = function["name"].as_str().unwrap_or_default();
            sections.entry(section(name)).or_default().push(row(function));
            total += 1;
        }
        for rows in sections.values_mut() {
            rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        }
    }
    Ok(json!({"sections":sections.into_iter().map(|(name, tools)| json!({"name":name,"tools":tools})).collect::<Vec<_>>(),"total":total}))
}

/// When each turn was sent, in seconds, from the gateway state saved with a conversation.
fn turn_times(authority: Option<&Value>) -> std::collections::HashMap<usize, f64> {
    authority.and_then(|authority| authority["receipts"].as_array()).into_iter().flatten()
        .filter_map(|receipt| Some((receipt["turn_index"].as_u64()? as usize, receipt["admitted_ns"].as_i64().filter(|ns| *ns > 0)?)))
        .map(|(index, ns)| (index, ns as f64 / 1e9)).collect()
}

fn complete_path(base: &Path, word: &str) -> Vec<Value> {
    let word = word.trim_start_matches('@');
    // "/name" lists the root folder: split at its only slash, the folder would read as empty,
    // the working folder.
    let (folder, prefix) = match word.rsplit_once('/') {
        Some(("", prefix)) => ("/", prefix),
        Some(pair) => pair,
        None => ("", word),
    };
    let mut names: Vec<_> = fs::read_dir(base.join(folder)).into_iter().flatten().flatten()
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path().is_dir()))
        .filter(|(name, _)| name.to_lowercase().starts_with(&prefix.to_lowercase()) && (prefix.starts_with('.') || !name.starts_with('.')))
        .collect();
    names.sort();
    names.into_iter().take(50).map(|(name, dir)| {
        let path = match folder { "" => name.clone(), "/" => format!("/{name}"), _ => format!("{folder}/{name}") };
        json!({"text":if dir { format!("{path}/") } else { path },"display":name,"kind":if dir {"folder"} else {"file"}})
    }).collect()
}

#[cfg(target_os = "macos")]
fn battery() -> Option<Value> {
    let output = std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().ok()?;
    battery_report(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(target_os = "macos", test))]
fn battery_report(text: &str) -> Option<Value> {
    let percent = text.split('%').next()?.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse::<u8>().ok()?;
    Some(json!({"available":true,"percent":percent,"plugged":text.contains("AC Power")}))
}

#[cfg(target_os = "linux")]
fn battery() -> Option<Value> {
    let mut plugged = false;
    let mut percent = None;
    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let read = |name: &str| fs::read_to_string(entry.path().join(name)).map(|text| text.trim().to_owned()).unwrap_or_default();
        match read("type").as_str() {
            "Battery" => percent = percent.or_else(|| read("capacity").parse::<u8>().ok()),
            "Mains" | "USB" => plugged |= read("online") == "1",
            _ => {}
        }
    }
    percent.map(|percent| json!({"available":true,"percent":percent,"plugged":plugged}))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn battery() -> Option<Value> {
    None
}

#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod tests;
