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
        "Compiling" => Some("Building CLI"),
        "Finished" | "Replacing" | "Replaced" | "Installed" => Some("Installing Mercury"),
        "Installing" if line.contains("mercury-cli v") => Some("Preparing Mercury"),
        _ => None,
    }
}

fn supports_progress(terminal: bool, term: Option<&std::ffi::OsStr>) -> bool {
    terminal && term != Some(std::ffi::OsStr::new("dumb"))
}

fn redraw(label: &str, shown: &str, interactive: bool, seconds: u64, previous: u64) -> bool {
    label != shown || (interactive && seconds != previous)
}

#[derive(Default)]
struct Diagnostics {
    lines: Vec<String>,
    verbose: bool,
}

impl Diagnostics {
    fn consume(&mut self, line: String) -> Option<&'static str> {
        if !self.verbose
            && let Some(next) = stage(&line)
        {
            return (next != "Preparing Mercury").then_some(next);
        }
        if line.trim_start().starts_with("error") {
            self.verbose = true;
        }
        if self.verbose {
            eprintln!("\r{line}");
        } else if self.lines.len() < 128 {
            self.lines.push(line);
        }
        None
    }

    fn replay(&self, success: bool) -> bool {
        !success && !self.verbose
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
    let interactive = supports_progress(
        io::stderr().is_terminal(),
        std::env::var_os("TERM").as_deref(),
    );
    let mut label = "Preparing Mercury";
    let mut shown = "";
    let mut previous = u64::MAX;
    let mut diagnostics = Diagnostics::default();
    loop {
        let seconds = start.elapsed().as_secs();
        if redraw(label, shown, interactive, seconds, previous) {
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
                if let Some(next) = diagnostics.consume(line) {
                    label = next;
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
    if diagnostics.replay(status.success()) {
        for line in diagnostics.lines {
            eprintln!("{line}");
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animation_requires_an_interactive_terminal_and_a_new_tick() {
        let dumb = Some(std::ffi::OsStr::new("dumb"));
        assert!(!supports_progress(true, dumb));
        assert!(!supports_progress(false, None));
        assert!(supports_progress(true, None));
        assert!(redraw("a", "b", false, 0, 0));
        assert!(!redraw("a", "a", false, 1, 0));
        assert!(!redraw("a", "a", true, 1, 1));
        assert!(redraw("a", "a", true, 2, 1));
    }

    #[test]
    fn silent_failures_replay_bounded_diagnostics() {
        let mut log = Diagnostics::default();
        assert_eq!(stage("Installing another-package v1"), None);
        assert_eq!(stage("Finished release"), Some("Installing Mercury"));
        assert_eq!(
            log.consume("Blocking waiting for file lock".into()),
            Some("Waiting for Cargo")
        );
        assert_eq!(
            stage("Installing mercury-cli v0.5.0"),
            Some("Preparing Mercury")
        );
        assert_eq!(log.consume("Installing mercury-cli v0.5.0".into()), None);
        assert!(log.lines.is_empty());
        for i in 0..130 {
            log.consume(i.to_string());
        }
        assert_eq!(log.lines.len(), 128);
        assert!(log.replay(false));
        assert!(!log.replay(true));
        log.consume("error: failed".into());
        assert_eq!(log.consume("Compiling something".into()), None);
        assert!(!log.replay(false));
        assert!(run(&mut Command::new("nonexistent-mercury-cargo-fixture")).is_err());
    }

    #[test]
    fn cargo_progress_does_not_swallow_errors() {
        assert_eq!(
            super::stage("  Compiling mercury-cli v0.5.0"),
            Some("Building CLI")
        );
        assert_eq!(
            super::stage("  Updating git repository"),
            Some("Downloading dependencies")
        );
        assert!(super::stage("error: could not compile").is_none());
    }
}
