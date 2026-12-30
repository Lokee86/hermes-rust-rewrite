//! Reviewed, local whole-profile import. No gateway or provider is started.
use anyhow::{Context, Result, bail, ensure};
use mercury_library::{ImportPreview, Library, ProfileImportReport, preview_upstream_profile};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const HELP: &str = "Usage:
  mercury-gateway import-profile preview --source DIR --data-dir DIR --plan FILE [--workspace OLD NEW] [--json]
  mercury-gateway import-profile apply --plan FILE --data-dir DIR --review ID [--json]

Preview writes a new review file, never the source or destination profile. Inspect
its items, destination and workspace replacements. Apply requires its review ID.
Keep the source app closed and retry the same plan after an interrupted import. A changed
source requires a new preview. Skills require review, routines stay paused and
accounts require sign-in. No provider or messaging connection is started.";

#[derive(Default)]
struct Options {
    action: String,
    source: Option<PathBuf>,
    destination: Option<PathBuf>,
    plan: Option<PathBuf>,
    review: Option<String>,
    workspaces: BTreeMap<PathBuf, PathBuf>,
    json: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    version: u32,
    source: PathBuf,
    destination: PathBuf,
    workspaces: BTreeMap<PathBuf, PathBuf>,
    fingerprints: BTreeMap<PathBuf, String>,
    preview: ImportPreview,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    review_id: String,
    plan: Plan,
}

fn value(args: &mut impl Iterator<Item = String>, option: &str) -> Result<String> {
    args.next()
        .filter(|s| !s.trim().is_empty() && !s.starts_with('-'))
        .with_context(|| format!("{option} requires a value"))
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>> {
    let Some(action) = args.next() else {
        bail!("Choose preview or apply. Use --help")
    };
    if matches!(action.as_str(), "--help" | "-h") {
        return Ok(None);
    }
    ensure!(
        matches!(action.as_str(), "preview" | "apply"),
        "Choose preview or apply. Use --help"
    );
    let mut options = Options {
        action,
        ..Options::default()
    };
    while let Some(arg) = args.next() {
        if !parse_option(&mut options, &arg, &mut args)? {
            return Ok(None);
        }
    }
    ensure!(
        options.action == "preview" || (options.source.is_none() && options.workspaces.is_empty()),
        "Source and workspaces belong to preview; apply uses the reviewed plan"
    );
    ensure!(
        options.action == "apply" || options.review.is_none(),
        "--review belongs to apply"
    );
    Ok(Some(options))
}

fn parse_option(
    options: &mut Options,
    arg: &str,
    args: &mut impl Iterator<Item = String>,
) -> Result<bool> {
    match arg {
        "--source" if options.source.is_none() => options.source = Some(value(args, arg)?.into()),
        "--data-dir" if options.destination.is_none() => {
            options.destination = Some(value(args, arg)?.into())
        }
        "--plan" if options.plan.is_none() => options.plan = Some(value(args, arg)?.into()),
        "--review" if options.review.is_none() => options.review = Some(value(args, arg)?),
        "--workspace" => {
            let old = value(args, arg)?.into();
            let new = value(args, arg)?.into();
            ensure!(
                options.workspaces.insert(old, new).is_none(),
                "Repeated workspace replacement"
            );
        }
        "--json" if !options.json => options.json = true,
        "--help" | "-h" => return Ok(false),
        _ => bail!("Unknown or repeated import-profile option. Use --help"),
    }
    Ok(true)
}

// Resolve existing ancestors without creating the destination during review.
fn resolved(path: &Path) -> Result<PathBuf> {
    if path.try_exists()? {
        return Ok(path.canonicalize()?);
    }
    ensure!(
        !path.components().any(|part| part == Component::ParentDir),
        "Resolve missing destination components before '..'"
    );
    let absolute = std::env::current_dir()?.join(path);
    let parent = absolute.parent().context("Choose a destination folder")?;
    Ok(resolved(parent)?.join(
        absolute
            .file_name()
            .context("Choose a destination folder")?,
    ))
}

fn separate(source: &Path, destination: &Path) -> Result<()> {
    ensure!(
        !source.starts_with(destination) && !destination.starts_with(source),
        "Source and destination profiles must be separate, non-overlapping folders"
    );
    for source_name in ["state.db", "projects.db"] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let source = source.join(format!("{source_name}{suffix}"));
            if !source.try_exists()? {
                continue;
            }
            for name in mercury_engine::db::LIVE_DATABASE_FILES {
                let target = destination.join(name);
                ensure!(
                    !target.try_exists()? || !same_file::is_same_file(&source, target)?,
                    "Source databases and their sidecars must be separate from the destination's {name}"
                );
            }
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&serde_json::to_vec(&path.canonicalize()?)?);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

// The library preview hashes attachments and profile text. Bind database rows,
// routines and skill bodies too, including changes that leave item labels intact.
fn fingerprints(root: &Path) -> Result<BTreeMap<PathBuf, String>> {
    let mut paths: Vec<PathBuf> = [
        "state.db",
        "state.db-wal",
        "state.db-journal",
        "projects.db",
        "projects.db-wal",
        "projects.db-journal",
        "cron/jobs.json",
    ]
    .into_iter()
    .map(|name| root.join(name))
    .filter(|path| path.is_file())
    .collect();
    let mut pending = vec![(root.join("skills"), 0)];
    while let Some((directory, depth)) = pending.pop() {
        if !directory.is_dir() || fs::symlink_metadata(&directory)?.file_type().is_symlink() {
            continue;
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() {
                paths.push(entry.path());
            }
            if kind.is_dir() && depth < 7 {
                pending.push((entry.path(), depth + 1));
            }
            ensure!(
                paths.len() + pending.len() <= 20_000,
                "Too many skill files for profile review"
            );
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(root)?.to_owned();
            let bytes = path.metadata()?.len();
            let digest = if relative.starts_with("skills") && bytes > 64 * 1024 {
                // The importer leaves oversized skill files pending. Bind their
                // size without reading payloads that can never be staged.
                format!("oversized:{bytes}")
            } else {
                ensure!(
                    bytes <= 4 * 1024 * 1024 * 1024,
                    "Source file exceeds the 4 GiB snapshot limit"
                );
                hash_file(&path)?
            };
            Ok((relative, digest))
        })
        .collect()
}

fn validate_workspaces(plan: &mut Plan) -> Result<()> {
    for (source, target) in &mut plan.workspaces {
        ensure!(
            !source.is_dir()
                && plan
                    .preview
                    .items
                    .iter()
                    .any(|item| item.workspace.as_ref() == Some(source)),
            "Only an unavailable workspace in the plan can be remapped"
        );
        *target = target
            .canonicalize()
            .context("Choose an existing replacement workspace")?;
        ensure!(
            target.is_dir(),
            "The replacement workspace must be a folder"
        );
    }
    Ok(())
}

fn review_id(plan: &Plan) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(plan)?)
        .to_hex()
        .to_string())
}

fn preview(options: &Options) -> Result<Review> {
    let source = options
        .source
        .as_ref()
        .context("Supply --source DIR")?
        .canonicalize()?;
    let destination = resolved(
        options
            .destination
            .as_ref()
            .context("Supply --data-dir DIR")?,
    )?;
    ensure!(
        !destination.try_exists()? || destination.is_dir(),
        "Choose a destination folder"
    );
    separate(&source, &destination)?;
    let before = fingerprints(&source)?;
    let preview = preview_upstream_profile(&source)?;
    ensure!(
        before == fingerprints(&source)?,
        "Source changed during preview; close the source app and review again"
    );
    let mut plan = Plan {
        version: 1,
        source,
        destination,
        workspaces: options.workspaces.clone(),
        fingerprints: before,
        preview,
    };
    validate_workspaces(&mut plan)?;
    Ok(Review {
        review_id: review_id(&plan)?,
        plan,
    })
}

fn save_review(path: &Path, review: &Review) -> Result<()> {
    let path = resolved(path)?;
    separate(&review.plan.source, &path)?;
    ensure!(
        !path.starts_with(&review.plan.destination),
        "Save the review outside the destination profile"
    );
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .context("Choose a new review file outside both profiles")?;
    file.write_all(&serde_json::to_vec_pretty(review)?)?;
    file.sync_all()?;
    Ok(())
}

fn apply(options: &Options) -> Result<ProfileImportReport> {
    let path = options.plan.as_ref().context("Supply --plan FILE")?;
    let file = fs::File::open(path)?;
    let review: Review = serde_json::from_reader(file.take(64 * 1024 * 1024))
        .context("Could not read the review file")?;
    let mut plan = review.plan;
    ensure!(
        plan.version == 1 && review.review_id == review_id(&plan)?,
        "Invalid review file; preview again"
    );
    ensure!(
        options.review.as_deref() == Some(review.review_id.as_str()),
        "Supply --review with the ID of the plan you inspected"
    );
    let destination = resolved(
        options
            .destination
            .as_ref()
            .context("Supply --data-dir DIR")?,
    )?;
    ensure!(
        destination == plan.destination,
        "Destination differs from the reviewed plan; preview again"
    );
    ensure!(
        plan.source.canonicalize()? == plan.source,
        "Source moved; preview again"
    );
    ensure!(
        !destination.try_exists()? || destination.is_dir(),
        "Choose a destination folder"
    );
    separate(&plan.source, &destination)?;
    ensure!(
        fingerprints(&plan.source)? == plan.fingerprints,
        "Source changed after review; preview again"
    );
    ensure!(
        preview_upstream_profile(&plan.source)? == plan.preview,
        "Source changed after review; preview again"
    );
    let reviewed_workspaces = plan.workspaces.clone();
    validate_workspaces(&mut plan)?;
    ensure!(
        reviewed_workspaces == plan.workspaces,
        "Workspace replacement changed; preview again"
    );
    ensure!(
        fingerprints(&plan.source)? == plan.fingerprints,
        "Source changed during review; preview again"
    );
    Library::open(destination)?.import_upstream_profile_with_workspaces(
        &plan.source,
        &plan.preview,
        &plan.workspaces,
    )
}

fn report_json(report: &ProfileImportReport) -> serde_json::Value {
    serde_json::json!({
        "projects": report.projects.iter().map(|project| &project.id).collect::<Vec<_>>(),
        "conversations": report.conversations.iter().map(|chat| serde_json::json!({
            "session_id": chat.session.id, "already_imported": chat.already_imported,
            "imported_messages": chat.imported_messages, "warnings": chat.warnings,
        })).collect::<Vec<_>>(),
        "copied": report.copied,
        "reviews": report.reviews.iter().map(|(item, review)| serde_json::json!({
            "item": item, "review": review,
        })).collect::<Vec<_>>(),
        "paused_routines": report.routines,
        "pending": report.pending,
    })
}

pub(super) fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let Some(options) = parse(args)? else {
        println!("{HELP}");
        return Ok(());
    };
    if options.action == "preview" {
        let review = preview(&options)?;
        save_review(
            options.plan.as_ref().context("Supply --plan FILE")?,
            &review,
        )?;
        if options.json {
            println!("{}", serde_json::to_string(&review)?);
        } else {
            println!(
                "Source: {}\nDestination: {}",
                review.plan.source.display(),
                review.plan.destination.display()
            );
            for (old, new) in &review.plan.workspaces {
                println!("Workspace: {} -> {}", old.display(), new.display());
            }
            for item in &review.plan.preview.items {
                println!("{:?}: {} — {}", item.disposition, item.label, item.reason);
            }
            println!(
                "Review ID: {}\nInspect the saved plan before applying it.",
                review.review_id
            );
        }
    } else {
        let report = apply(&options)?;
        if options.json {
            println!("{}", report_json(&report));
        } else {
            println!(
                "{} projects, {} conversations, {} skill reviews, {} paused routines, {} pending items",
                report.projects.len(),
                report.conversations.len(),
                report.reviews.len(),
                report.routines.len(),
                report.pending.len()
            );
            for (item, review) in &report.reviews {
                println!(
                    "Skill review: {} — {} ({:?})",
                    item.label, review.id, review.status
                );
            }
            for chat in &report.conversations {
                for warning in &chat.warnings {
                    println!("Chat {}: {warning}", chat.session.id);
                }
            }
            for item in &report.pending {
                println!("Pending: {} — {}", item.label, item.reason);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
