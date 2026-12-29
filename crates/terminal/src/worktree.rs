//! Read-only Git worktree audit and conservative reclaim planning.
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::SystemTime,
};

#[derive(Args, Debug)]
pub struct WorktreeArgs {
    /// Repository or a directory inside its checkout.
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    /// Restrict planning to directories at least this many days old.
    #[arg(long, global = true, value_parser = days)]
    older_than: Option<f64>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand, Debug)]
enum Action {
    #[command(alias = "ls", alias = "audit")]
    List,
    /// Preview reclaim decisions without modifying files, refs or registrations.
    Prune {
        #[arg(long)]
        dry_run: bool,
        #[arg(long, conflicts_with = "branches_only")]
        trees_only: bool,
        #[arg(long, conflicts_with = "trees_only")]
        branches_only: bool,
    },
}

fn days(text: &str) -> std::result::Result<f64, String> {
    let number: f64 = text
        .parse()
        .map_err(|_| "Use a non-negative number of days".to_owned())?;
    if number.is_finite() && number >= 0.0 {
        Ok(number)
    } else {
        Err("Use a finite non-negative number of days".into())
    }
}

/// Audit only: this module never removes a tree, changes a branch, or prunes Git metadata.
pub fn run(args: WorktreeArgs) -> Result<()> {
    let json_output = args.json;
    let (value, pruning) = audit(args)?;
    if json_output {
        output_line!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print_human(&value, pruning);
    }
    Ok(())
}

fn audit(args: WorktreeArgs) -> Result<(Value, bool)> {
    if matches!(args.action, Some(Action::Prune { dry_run: false, .. })) {
        bail!("Only read-only prune planning is available; use worktree prune --dry-run");
    }
    let requested = args.repo.unwrap_or(std::env::current_dir()?);
    let root_text = git(&requested, ["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(
        std::str::from_utf8(&root_text.stdout)
            .context("Repository path is not UTF-8")?
            .trim_end_matches('\n'),
    );
    let registrations = git(&root, ["worktree", "list", "--porcelain", "-z"])?;
    let trees = parse(&registrations.stdout)?;
    ensure!(!trees.is_empty(), "Git returned no worktree registrations");
    let primary = trees[0].path.clone();
    let checked_out: BTreeSet<_> = trees
        .iter()
        .filter_map(|tree| tree.branch.clone())
        .collect();
    let mut rows = Vec::new();
    let now = SystemTime::now();
    for (index, tree) in trees.iter().enumerate() {
        rows.push(audit_tree(tree, &primary, index == 0, args.older_than, now));
    }
    let branches = audit_branches(&root, &checked_out)?;
    let (pruning, trees_only, branches_only) = match args.action {
        Some(Action::Prune {
            trees_only,
            branches_only,
            ..
        }) => (true, trees_only, branches_only),
        _ => (false, false, false),
    };
    let value = if pruning {
        let mut actions = Vec::new();
        if !branches_only {
            for row in &rows {
                if row["verdict"] == "review-metadata" {
                    actions.push(json!({"kind":"review-missing-registration","path":row["path"],"reason":row["reason"]}));
                }
            }
        }
        if !trees_only {
            for branch in &branches {
                if branch["verdict"] == "review-merged" {
                    actions.push(json!({"kind":"review-merged-branch","branch":branch["name"],"reason":branch["reason"]}));
                }
            }
        }
        json!({"repo":primary,"dry_run":true,"actions":actions,"preserved":rows,"branches":branches,
            "note":"Read-only plan. Existing trees remain protected until ownership, live-use and complete archive checks are supported."})
    } else {
        let (managed, external): (Vec<_>, Vec<_>) =
            rows.into_iter().partition(|row| row["managed"] == true);
        json!({"repo":primary,"trees":managed,"external_trees":external,"branches":branches})
    };
    Ok((value, pruning))
}

pub fn inspect(root: &Path, line: &str) -> Result<String> {
    let mut parts = line.split_whitespace();
    if parts.next() == Some("/worktree") {
        let action = match parts.collect::<Vec<_>>().as_slice() {
            [] | ["list"] => Some(Action::List),
            ["prune", "--dry-run"] => Some(Action::Prune {
                dry_run: true,
                trees_only: false,
                branches_only: false,
            }),
            _ => bail!("Use /worktree list or /worktree prune --dry-run"),
        };
        let (value, _) = audit(WorktreeArgs {
            repo: Some(root.to_owned()),
            json: true,
            older_than: None,
            action,
        })?;
        return Ok(serde_json::to_string_pretty(&value)?);
    }
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
    ];
    let mut parts = parts.peekable();
    match parts.peek().copied() {
        Some("staged") => {
            parts.next();
            args.push("--cached");
        }
        Some("all") => {
            parts.next();
            args.push("HEAD");
        }
        Some("session") => bail!("Session-scoped diffs need a recorded Git baseline"),
        _ => {}
    }
    if parts.peek() == Some(&"--stat") {
        parts.next();
        args.push("--stat");
    }
    args.push("--");
    args.extend(parts);
    let output = git(root, args)?;
    if output.stdout.is_empty() {
        return Ok("No changes.".into());
    }
    ensure!(
        output.stdout.len() <= 1024 * 1024,
        "Diff too large. Try /diff --stat"
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git<I, S>(root: &Path, args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = git_command(root)
        .args(args)
        .output()
        .context("Could not run Git")?;
    ensure!(
        output.status.success(),
        "Git audit failed: {}",
        safe(&String::from_utf8_lossy(&output.stderr))
    );
    Ok(output)
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--no-optional-locks")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-C",
        ])
        .arg(root);
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    command
}

#[derive(Debug, Default)]
struct Tree {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
    prunable: bool,
    bare: bool,
}

fn parse(bytes: &[u8]) -> Result<Vec<Tree>> {
    let mut trees = Vec::new();
    let mut current = Tree::default();
    for field in bytes.split(|byte| *byte == 0) {
        if field.is_empty() {
            if !current.path.as_os_str().is_empty() {
                trees.push(std::mem::take(&mut current));
            }
            continue;
        }
        let field = std::str::from_utf8(field).context("Git worktree metadata is not UTF-8")?;
        if let Some(path) = field.strip_prefix("worktree ") {
            ensure!(
                current.path.as_os_str().is_empty(),
                "Malformed Git worktree record"
            );
            current.path = PathBuf::from(path);
            ensure!(
                current.path.is_absolute(),
                "Git returned a relative worktree path"
            );
        } else if let Some(head) = field.strip_prefix("HEAD ") {
            current.head = Some(head.into());
        } else if let Some(branch) = field.strip_prefix("branch ") {
            current.branch = Some(branch.into());
        } else if field == "bare" {
            current.bare = true;
        } else if field == "locked" || field.starts_with("locked ") {
            current.locked = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            current.prunable = true;
        }
    }
    if !current.path.as_os_str().is_empty() {
        trees.push(current);
    }
    Ok(trees)
}

fn managed(path: &Path, primary: &Path) -> bool {
    let directory = primary.join(".worktrees");
    path.parent() == Some(directory.as_path())
        && fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir())
}

fn dirty(path: &Path) -> Result<bool> {
    let output = git(
        path,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(!output.stdout.is_empty())
}

fn audit_tree(
    tree: &Tree,
    primary: &Path,
    first: bool,
    older_than: Option<f64>,
    now: SystemTime,
) -> Value {
    let is_managed = managed(&tree.path, primary);
    let metadata = fs::symlink_metadata(&tree.path);
    let missing = metadata
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let age = metadata
        .as_ref()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| now.duration_since(modified).ok())
        .map(|age| age.as_secs_f64() / 86400.0);
    let symlink = metadata
        .as_ref()
        .is_ok_and(|meta| meta.file_type().is_symlink());
    let status = if metadata.as_ref().is_ok_and(|m| m.is_dir()) && !tree.bare {
        dirty(&tree.path).ok()
    } else {
        None
    };
    let (verdict, reason) = classify(
        tree, first, is_managed, missing, symlink, status, age, older_than,
    );
    json!({"name":tree.path.file_name().and_then(|name|name.to_str()).unwrap_or(""),
        "path":tree.path,"head":tree.head,"branch":tree.branch,"locked":tree.locked,"bare":tree.bare,
        "missing":missing,"managed":is_managed,"dirty":status,"directory_age_days":age,
        "verdict":verdict,"reason":reason})
}

#[allow(clippy::too_many_arguments)]
fn classify(
    tree: &Tree,
    first: bool,
    managed: bool,
    missing: bool,
    symlink: bool,
    dirty: Option<bool>,
    age: Option<f64>,
    minimum: Option<f64>,
) -> (&'static str, &'static str) {
    if first || tree.bare {
        return ("keep", "Primary or bare repository");
    }
    if tree.locked {
        return ("keep", "Git worktree lock protects this registration");
    }
    if !managed {
        return ("keep", "External or unproven ownership; never reclaim");
    }
    if symlink {
        return (
            "keep",
            "Worktree path is a symlink; never follow it for reclaim",
        );
    }
    if missing {
        return if minimum.is_some() {
            ("keep", "Missing directory has no verifiable age")
        } else if tree.prunable {
            (
                "review-metadata",
                "Git marks this missing managed registration prunable; metadata only",
            )
        } else {
            ("keep", "Missing registration needs Git verification")
        };
    }
    if minimum.is_some_and(|minimum| age.is_none_or(|age| age < minimum)) {
        return (
            "keep",
            "Directory is younger than --older-than, or its age is unavailable",
        );
    }
    match dirty {
        Some(true) => ("keep", "Uncommitted or untracked work must be retained"),
        None => (
            "keep",
            "Git status could not be inspected; preserve conservatively",
        ),
        Some(false) => (
            "keep",
            "Clean status does not prove inactivity, ownership or complete recoverability",
        ),
    }
}

fn audit_branches(root: &Path, occupied: &BTreeSet<String>) -> Result<Vec<Value>> {
    let output = git(
        root,
        [
            "for-each-ref",
            "--format=%(refname)%00%(upstream)%00",
            "refs/heads",
        ],
    )?;
    let text = std::str::from_utf8(&output.stdout).context("Branch metadata is not UTF-8")?;
    let mut rows = Vec::new();
    for row in text.lines() {
        let mut fields = row.split('\0');
        let name = fields.next().context("Missing branch name")?;
        let upstream = fields.next().unwrap_or("");
        let short = name.strip_prefix("refs/heads/").unwrap_or(name);
        let (verdict, reason) = if occupied.contains(name) {
            ("keep", "Branch is checked out")
        } else if matches!(short, "main" | "master" | "trunk" | "develop") || upstream.is_empty() {
            ("keep", "Protected branch or no configured upstream")
        } else {
            let merged = git_command(root)
                .args(["merge-base", "--is-ancestor", name, upstream])
                .status()
                .context("Could not check upstream ancestry")?;
            if merged.success() {
                (
                    "review-merged",
                    "Fully reachable from configured upstream; preview only",
                )
            } else {
                ("keep", "Upstream ancestry is not proven")
            }
        };
        rows.push(
            json!({"name":short,"ref":name,"upstream":upstream,"verdict":verdict,"reason":reason}),
        );
    }
    Ok(rows)
}

fn safe(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn print_human(value: &Value, pruning: bool) {
    println!("Repository: {}", safe(value["repo"].as_str().unwrap_or("")));
    if pruning {
        println!("Read-only prune plan; no files, branches or registrations changed.");
        for action in value["actions"].as_array().into_iter().flatten() {
            println!(
                "  {}: {}",
                safe(action["kind"].as_str().unwrap_or("")),
                safe(&action.to_string())
            );
        }
        if value["actions"].as_array().is_some_and(Vec::is_empty) {
            println!("No reclaim candidates verified.");
        }
    }
    for key in if pruning {
        &["preserved"][..]
    } else {
        &["trees", "external_trees"][..]
    } {
        for row in value[*key].as_array().into_iter().flatten() {
            println!(
                "  {}  [{}] {}",
                safe(row["path"].as_str().unwrap_or("")),
                row["verdict"].as_str().unwrap_or("keep"),
                row["reason"].as_str().unwrap_or("")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_nul_parser_preserves_spaces_newlines_and_unicode() {
        let root = if cfg!(windows) { "C:/repo" } else { "/repo" };
        let child = format!("{root}/.worktrees/界 name\nline");
        let output = format!(
            "worktree {root}\0HEAD aaa\0branch refs/heads/main\0\0worktree {child}\0HEAD bbb\0locked manual\0\0"
        );
        let records = parse(output.as_bytes()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].path, PathBuf::from(child));
        assert!(records[1].locked);
    }

    #[test]
    fn relative_or_non_utf8_registration_is_refused() {
        assert!(parse(b"worktree relative\0\0").is_err());
        assert!(parse(b"worktree /repo/\xff\0\0").is_err());
    }

    #[test]
    fn external_locked_and_dirty_trees_are_always_preserved() {
        let tree = Tree::default();
        assert_eq!(
            classify(&tree, false, false, true, false, Some(false), None, None).0,
            "keep"
        );
        assert_eq!(
            classify(
                &Tree {
                    locked: true,
                    ..Default::default()
                },
                false,
                true,
                true,
                false,
                None,
                None,
                None
            )
            .0,
            "keep"
        );
        assert_eq!(
            classify(
                &tree,
                false,
                true,
                false,
                false,
                Some(true),
                Some(100.0),
                Some(1.0)
            )
            .0,
            "keep"
        );
        assert_eq!(
            classify(
                &tree,
                false,
                true,
                false,
                true,
                Some(false),
                Some(100.0),
                None
            )
            .0,
            "keep"
        );
    }

    #[test]
    fn only_git_verified_missing_managed_metadata_can_be_reviewed() {
        let tree = Tree {
            prunable: true,
            ..Default::default()
        };
        assert_eq!(
            classify(&tree, false, true, true, false, None, None, None).0,
            "review-metadata"
        );
        assert_eq!(
            classify(&tree, false, true, true, false, None, None, Some(1.0)).0,
            "keep"
        );
        assert_eq!(
            classify(&tree, true, true, true, false, None, None, None).0,
            "keep"
        );
    }

    #[test]
    fn finite_nonnegative_age_is_required() {
        for invalid in ["-1", "NaN", "inf", "words"] {
            assert!(days(invalid).is_err());
        }
        assert_eq!(days("0.5").unwrap(), 0.5);
    }

    #[test]
    fn managed_tree_classification_checks_location_and_age() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let work = root.join(".worktrees");
        let path = work.join("preview");
        assert!(!managed(&path, root));
        fs::create_dir_all(&path)?;
        assert!(managed(&path, root));
        assert!(!managed(&root.join("other"), root));
        let tree = Tree {
            path: path.clone(),
            ..Default::default()
        };
        let threshold = |age| {
            classify(
                &tree,
                false,
                true,
                false,
                false,
                Some(false),
                Some(age),
                Some(1.),
            )
            .1
        };
        assert!(threshold(1.).contains("Clean status"));
        assert!(threshold(0.9).contains("younger"));
        let raw = format!(
            "worktree {}\0prunable\0\0worktree {}\0prunable missing\0\0",
            root.display(),
            path.display()
        );
        let parsed = parse(raw.as_bytes())?;
        assert!(parsed[0].prunable && parsed[1].prunable);
        assert_eq!(safe("ok\x1b\n"), "ok");
        Ok(())
    }

    #[test]
    fn plans_merge_candidates_and_missing_registrations_without_deleting() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path();
        git(root, ["init", "--quiet", "-b", "main"])?;
        fs::write(root.join("note"), "initial\n")?;
        git(root, ["add", "note"])?;
        git(
            root,
            [
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ],
        )?;
        assert!(!dirty(root)?);
        git(root, ["branch", "--track", "done", "main"])?;
        git(root, ["branch", "--track", "develop", "main"])?;
        git(root, ["branch", "--no-track", "private", "main"])?;
        git(
            root,
            ["worktree", "add", "--detach", ".worktrees/temporary"],
        )?;
        let listing: Value = serde_json::from_str(&inspect(root, "/worktree list")?)?;
        let row = &listing["trees"][0];
        assert_eq!(row["managed"], true);
        assert_eq!(row["dirty"], false);
        assert_eq!(listing["external_trees"][0]["managed"], false);
        assert!(row["directory_age_days"].as_f64().unwrap() < 0.01);
        let plan: Value = serde_json::from_str(&inspect(root, "/worktree prune --dry-run")?)?;
        assert_eq!(plan["actions"].as_array().unwrap().len(), 1);
        assert_eq!(plan["actions"][0]["branch"], "done");
        let bare = Tree {
            path: root.into(),
            bare: true,
            ..Default::default()
        };
        let modified = fs::symlink_metadata(&bare.path)?.modified()?;
        let later = modified + std::time::Duration::from_secs(36 * 3600);
        let report = audit_tree(&bare, root, false, None, later);
        assert!(report["dirty"].is_null());
        assert_eq!(report["directory_age_days"], 1.5);
        fs::rename(root.join(".worktrees/temporary"), root.join("moved"))?;
        let plan: Value = serde_json::from_str(&inspect(root, "/worktree prune --dry-run")?)?;
        assert_eq!(plan["actions"].as_array().unwrap().len(), 2, "{plan}");
        assert_eq!(plan["actions"][0]["kind"], "review-missing-registration");
        assert_eq!(plan["actions"][1]["branch"], "done");
        assert!(inspect(root, "/worktree prune").is_err());
        for trees_only in [false, true] {
            let args = WorktreeArgs {
                repo: Some(root.into()),
                json: true,
                older_than: None,
                action: Some(Action::Prune {
                    dry_run: true,
                    trees_only,
                    branches_only: !trees_only,
                }),
            };
            let (plan, pruning) = audit(args)?;
            assert!(pruning);
            assert_eq!(plan["actions"].as_array().unwrap().len(), 1);
            assert_eq!(
                plan["actions"][0]["kind"],
                if trees_only {
                    "review-missing-registration"
                } else {
                    "review-merged-branch"
                }
            );
        }
        fs::write(root.join("note"), "modified\n")?;
        git(root, ["add", "note"])?;
        assert!(inspect(root, "/diff all")?.contains("+modified"));
        assert!(inspect(root, "/diff staged --stat")?.contains("file changed"));
        assert!(inspect(root, "/diff session").is_err());
        let destructive = WorktreeArgs {
            repo: Some(root.into()),
            json: false,
            older_than: None,
            action: Some(Action::Prune {
                dry_run: false,
                trees_only: false,
                branches_only: false,
            }),
        };
        assert!(run(destructive).is_err());
        git(root, ["show-ref", "--verify", "refs/heads/done"])?;
        assert_eq!(fs::read_to_string(root.join("note"))?, "modified\n");
        assert!(root.join("moved/note").is_file());
        Ok(())
    }

    #[test]
    fn status_audit_keeps_untracked_files_and_does_not_create_an_index() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .arg(home.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(home.path().join("unsaved.txt"), "retain me").unwrap();
        assert!(dirty(home.path()).unwrap());
        assert_eq!(
            fs::read_to_string(home.path().join("unsaved.txt")).unwrap(),
            "retain me"
        );
        assert!(!home.path().join(".git/index").exists());
    }
}
