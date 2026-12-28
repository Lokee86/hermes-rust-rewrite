//! The source installer and the built-in updater share this Cargo display.
use std::{
    io::{self, BufRead, BufReader, IsTerminal, Write},
    process::{Command, ExitStatus, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    time::{Duration, Instant},
};

fn stage(line: &str) -> Option<&'static str> {
    let key = line.split_whitespace().next()?;
    match key {
        "Updating" | "Downloading" | "Downloaded" | "Fetching" => Some("Downloading dependencies"),
        "Compiling" | "Blocking" if line.contains("file lock") => Some("Waiting for Cargo"),
        "Compiling" => Some("Building CLI and TUI"),
        "Finished" | "Replacing" | "Replaced" | "Installed" => Some("Installing Mercury"),
        "Installing" if line.contains("mercury-cli v") => Some("Preparing Mercury"),
        _ => None,
    }
}

pub fn run(cmd: &mut Command) -> io::Result<ExitStatus> {
    let mut child = cmd
        .env("CARGO_TERM_PROGRESS_WHEN", "never")
        .arg("--color")
        .arg("never")
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().expect("piped Cargo diagnostics");
    let (tx, rx) = mpsc::sync_channel(64);
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let start = Instant::now();
    let interactive = io::stderr().is_terminal()
        && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"));
    let mut label = "Preparing Mercury";
    let mut shown = "";
    let mut previous = u64::MAX;
    let mut errors = Vec::new();
    let mut verbose = false;
    loop {
        let seconds = start.elapsed().as_secs();
        if label != shown || (interactive && seconds != previous) {
            let prefix = if interactive { "\r\x1b[2K" } else { "" };
            let suffix = if interactive { "" } else { "\n" };
            eprint!(
                "{prefix}  ◇  {label}  ·  {}:{:02}{suffix}",
                seconds / 60,
                seconds % 60
            );
            let _ = io::stderr().flush();
            previous = seconds;
            shown = label;
        }
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(line)) => {
                if !verbose && let Some(next) = stage(&line) {
                    if next != "Preparing Mercury" {
                        label = next;
                    }
                    continue;
                }
                if line.trim_start().starts_with("error") {
                    verbose = true;
                }
                if verbose {
                    eprintln!("\r{line}");
                } else if errors.len() < 128 {
                    errors.push(line);
                }
            }
            Ok(Err(err)) => eprintln!("Cargo output: {err}"),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = reader.join();
    if interactive {
        eprintln!();
    }
    let status = child.wait()?;
    if !status.success() && !verbose {
        for line in errors {
            eprintln!("{line}");
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cargo_progress_does_not_swallow_errors() {
        assert_eq!(
            super::stage("  Compiling mercury-cli v0.5.0"),
            Some("Building CLI and TUI")
        );
        assert_eq!(
            super::stage("  Updating git repository"),
            Some("Downloading dependencies")
        );
        assert!(super::stage("error: could not compile").is_none());
    }
}
