//! Run with rustc --edition 2024 from a Mercury source checkout.
#[path = "src/progress.rs"]
mod progress;
use std::{
    env,
    io::{self, IsTerminal},
    path::PathBuf,
    process::{Command, ExitCode},
};

fn main() -> io::Result<ExitCode> {
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".cargo")))
        .ok_or_else(|| io::Error::other("Set CARGO_HOME"))?;
    let dir = PathBuf::from(file!()).canonicalize()?;
    eprintln!("\n  Mercury  ·  Setup\n");
    let mut cargo = Command::new("cargo");
    cargo
        .args(["install", "--locked", "--root"])
        .arg(&home)
        .arg("--path")
        .arg(dir.parent().unwrap());
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, None) => {}
        (Some(flag), None) if flag == "--debug" => {
            cargo.arg("--debug");
        }
        _ => return Err(io::Error::other("Usage: mercury-install [--debug]")),
    }
    if !progress::run(&mut cargo)?.success() {
        return Ok(ExitCode::FAILURE);
    }
    let exe = home
        .join("bin")
        .join(format!("mercury-cli{}", env::consts::EXE_SUFFIX));
    eprintln!("  ✓  Installed {}", exe.display());
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        if !Command::new(exe).arg("setup").status()?.success() {
            return Ok(ExitCode::FAILURE);
        }
    } else {
        eprintln!("  Run mercury-cli setup in your terminal.");
    }
    Ok(ExitCode::SUCCESS)
}
