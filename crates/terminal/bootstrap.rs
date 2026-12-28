//! Download the native terminal without requiring a local toolchain.
#[path = "src/release.rs"]
mod release;
use std::{
    env,
    io::{self, IsTerminal},
    process::Command,
};

fn main() -> io::Result<()> {
    let exe = release::install()?;
    if !release::managed(&exe.canonicalize()?) {
        return Err(io::Error::other("Installation could not be verified"));
    }
    let bin = exe.parent().expect("installed binary");
    let path = env::var_os("PATH").unwrap_or_default();
    if !env::split_paths(&path).any(|dir| dir == bin) {
        eprintln!("     Add {} to PATH for future sessions.", bin.display());
    }
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        if !Command::new(&exe).arg("setup").status()?.success() {
            return Err(io::Error::other("Setup did not complete"));
        }
    } else {
        eprintln!(
            "     Run \"{}\" setup to choose your preferences.",
            exe.display()
        );
    }
    Ok(())
}
