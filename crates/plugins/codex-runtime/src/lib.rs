//! Opt-in, local Codex app-server conversation adapter. No listener or tool grants.
mod protocol;

use anyhow::{Context, Result, ensure};
use mercury_engine::{CancellationToken, settings::ProfileSettings};
use protocol::{Outcome, Report, Wire};
use serde::Deserialize;
use serde_json::json;
use std::{
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::{io::BufReader, process::Command, time::timeout};

const HELP: &str = "mercury-gateway codex-runtime list PROFILE | run PROFILE ABSOLUTE_CODEX_PATH (prompt on stdin)";
const MAX_PROMPT: u64 = 32 * 1024;

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
struct Selection {
    enabled: bool,
    project: PathBuf,
    model: String,
    provider: String,
}

fn selected(root: &Path, local: impl FnOnce(&Path) -> bool) -> Result<Option<Selection>> {
    let file = match File::open(root.join("codex-runtime.json")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    ensure!(
        file.metadata()?.len() <= 65536,
        "Runtime configuration exceeds 64 KiB"
    );
    let mut selection: Selection = serde_json::from_reader(file.take(65537))?;
    if !selection.enabled || !local(root) {
        return Ok(None);
    }
    ensure!(
        selection.project.is_absolute(),
        "Select an absolute project directory"
    );
    selection.project = selection.project.canonicalize()?;
    ensure!(selection.project.is_dir(), "Expected a project directory");
    for name in [&selection.model, &selection.provider] {
        ensure!(
            !name.is_empty() && name.len() <= 256 && !name.contains(char::is_whitespace),
            "Select a model and provider"
        );
    }
    Ok(Some(selection))
}

// Only the local operator supplies the executable. A profile or prompt cannot select a program.
// Keep the runtime's own sign-in, settings and state separate from other profiles.
fn command(root: &Path, project: &Path, executable: &Path) -> Result<Command> {
    ensure!(
        executable.is_absolute() && executable.is_file(),
        "Specify the absolute path to Codex"
    );
    let home = root.join("codex-runtime").canonicalize()?;
    ensure!(
        home.is_dir() && home.parent() == Some(root),
        "Expected a profile-local Codex home"
    );
    let mut child = Command::new(executable);
    child
        .args(["app-server", "--stdio"])
        .current_dir(project)
        .env_clear();
    for name in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            child.env(name, value);
        }
    }
    for name in ["CODEX_HOME", "HOME", "USERPROFILE"] {
        child.env(name, &home);
    }
    for option in [
        "features.shell_tool=false",
        "features.unified_exec=false",
        "features.plugins=false",
        "features.image_generation=false",
        "features.view_image=false",
        "features.multi_agent=false",
        "features.multi_agent_v2=false",
        "web_search=\"disabled\"",
    ] {
        child.args(["-c", option]);
    }
    child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(child)
}

async fn run(
    root: &Path,
    selection: &Selection,
    executable: &Path,
    prompt: &str,
    cancel: &CancellationToken,
    output: &mut impl Write,
) -> Result<Outcome> {
    let settings = ProfileSettings::load(root)?;
    let mut report = Report::new(&settings, selection);
    let outcome = if cancel.is_cancelled() {
        Outcome::Cancelled
    } else if let Ok(mut child) =
        command(root, &selection.project, executable).and_then(|mut c| Ok(c.spawn()?))
    {
        let mut wire = Wire {
            reader: BufReader::new(child.stdout.take().context("Missing runtime output")?),
            writer: child.stdin.take().context("Missing runtime input")?,
            settings: &settings,
            output,
            report: &mut report,
            turn: None,
        };
        let outcome = wire.converse(selection, prompt, cancel).await;
        drop(wire);
        if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
            child.kill().await?;
        }
        outcome
    } else {
        Outcome::Unavailable
    };
    report.finish(outcome, output)?;
    Ok(outcome)
}

fn read_prompt(
    input: impl Read,
    root: &Path,
    selection: &Selection,
    local: impl FnOnce(&Path) -> bool,
) -> Result<String> {
    let mut prompt = String::new();
    input.take(MAX_PROMPT + 1).read_to_string(&mut prompt)?;
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT as usize,
        "Expected a prompt of at most 32 KiB"
    );
    // The operator may have disabled the runtime or switched projects while stdin was open.
    ensure!(
        selected(root, local)?.as_ref() == Some(selection),
        "The runtime selection changed while reading input"
    );
    Ok(prompt)
}

/// One explicit operator turn. Normal provider selection and chat history are untouched.
pub async fn serve(
    mut args: impl Iterator<Item = OsString>,
    local: impl Fn(&Path) -> bool,
) -> Result<ExitCode> {
    let action = args.next().context(HELP)?;
    let root = PathBuf::from(args.next().context(HELP)?).canonicalize()?;
    ensure!(root.is_dir(), "Expected a profile directory");
    let selection = selected(&root, &local)?;
    if action == "list" {
        ensure!(args.next().is_none(), HELP);
        let available =
            selection.map(|s| json!({"runtime":"codex", "provider":s.provider, "model":s.model}));
        println!("{}", json!(available.into_iter().collect::<Vec<_>>()));
        return Ok(ExitCode::SUCCESS);
    }
    let executable = PathBuf::from(args.next().context(HELP)?);
    ensure!(action == "run" && args.next().is_none(), HELP);
    let selection = selection.context("Codex runtime unavailable for this profile")?;
    let prompt = read_prompt(std::io::stdin(), &root, &selection, local)?;
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let interrupt = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let result = run(
        &root,
        &selection,
        &executable,
        &prompt,
        &cancel,
        &mut std::io::stdout(),
    )
    .await;
    interrupt.abort();
    Ok(exit_code(result?))
}

fn exit_code(outcome: Outcome) -> ExitCode {
    match outcome {
        Outcome::Completed => ExitCode::SUCCESS,
        Outcome::Cancelled => ExitCode::from(130),
        Outcome::Failed | Outcome::Unavailable => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests;
