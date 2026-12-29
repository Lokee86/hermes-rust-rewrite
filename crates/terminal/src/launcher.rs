//! Cargo owns the long command. A short link follows upgrades without replacing Desktop.
use anyhow::{Context, Result, ensure};
use std::{env, fs, path::Path, process::Command};

use crate::release::REPO;
fn executable(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

fn installed_root(exe: &Path) -> Option<&Path> {
    let bin = exe.parent()?;
    if bin.file_name()? != "bin" || exe.file_name()? != executable("mercury-cli").as_str() {
        return None;
    }
    let root = bin.parent()?;
    root.join(".crates2.json").is_file().then_some(root)
}

fn short_link(exe: &Path, path: &std::ffi::OsStr) -> Result<bool> {
    let alias = exe.with_file_name(executable("mercury"));
    for dir in env::split_paths(path) {
        let found = dir.join(executable("mercury"));
        if found.try_exists()? {
            return Ok(found.canonicalize()? == exe);
        }
    }
    if alias.symlink_metadata().is_ok() {
        return Ok(alias.canonicalize().is_ok_and(|p| p == exe));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        exe.file_name().context("Missing terminal filename")?,
        &alias,
    )?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(exe, &alias)?;
    Ok(cfg!(any(unix, windows)))
}

pub fn link() -> &'static str {
    let Ok(exe) = env::current_exe().and_then(fs::canonicalize) else {
        return "mercury-cli";
    };
    link_for(&exe, &env::var_os("PATH").unwrap_or_default())
}

fn link_for(exe: &Path, path: &std::ffi::OsStr) -> &'static str {
    if (installed_root(exe).is_some() || crate::release::managed(exe))
        && short_link(exe, path).unwrap_or(false)
    {
        return "mercury";
    }
    "mercury-cli"
}

fn channel(root: &Path) -> Result<&'static str> {
    let data = fs::read(root.join(".crates2.json"))?;
    let records: serde_json::Value = serde_json::from_slice(&data)?;
    let installs = records["installs"]
        .as_object()
        .context("Missing Cargo install records")?;
    let _ = installs
        .iter()
        .find(|(id, meta)| {
            id.starts_with("mercury-cli ")
                && meta["bins"]
                    .as_array()
                    .is_some_and(|bins| bins.iter().any(|bin| bin == &executable("mercury-cli")))
        })
        .context("Cargo does not manage this installation")?;
    Ok("main")
}

fn install_command(root: &Path, branch: &str) -> Command {
    let mut cmd = Command::new("cargo");
    // A shared target directory can reuse an older git checkout at the same
    // package version. Give Cargo its normal per-install target instead.
    cmd.env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .current_dir(root)
        .args(["install", "--locked", "--root"])
        .arg(root)
        .args([
            "--git",
            REPO,
            "--branch",
            branch,
            "--bin",
            "mercury-cli",
            "mercury-cli",
        ]);
    cmd
}

pub fn update(main: bool) -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    if crate::release::managed(&exe) {
        ensure!(
            !main,
            "Prebuilt installs follow stable releases. Use a source install for Git branches."
        );
        crate::release::install()?;
        return Ok(());
    }
    let root = installed_root(&exe)
        .context("Update requires a Cargo installation. See the terminal install guide.")?;
    let branch = channel(root)?;
    eprintln!(
        "  ◈  Mercury  ·  updating from {branch}\n     Building the CLI. This may take a few minutes."
    );
    let status = crate::progress::run(&mut install_command(root, branch))
        .context("Could not start Cargo. Check your Rust installation.")?;
    ensure!(
        status.success(),
        "Update failed. Check the build output and your network connection."
    );
    eprintln!("  ✓  Mercury is up to date.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cargo_only_updates_the_terminal_from_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = install_command(tmp.path(), "main");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(cmd.get_current_dir(), Some(tmp.path()));
        assert!(args.contains(&std::ffi::OsStr::new("--locked")));
        assert!(args.contains(&std::ffi::OsStr::new(REPO)));
        assert!(!args.contains(&std::ffi::OsStr::new("--force")));
        assert_eq!(args.last().unwrap().to_str(), Some("mercury-cli"));
    }
    #[test]
    fn leaves_an_existing_desktop_command_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let desktop = tmp.path().join(executable("mercury"));
        fs::write(&desktop, "desktop").unwrap();
        assert!(
            !short_link(
                &tmp.path().join(executable("mercury-cli")),
                tmp.path().as_os_str()
            )
            .unwrap()
        );
        assert_eq!(fs::read_to_string(desktop).unwrap(), "desktop");
    }
}

#[cfg(test)]
mod installation_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_cargo_installation_can_reuse_its_own_alias() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let bin = root.join("bin");
        fs::create_dir(&bin)?;
        let exe = bin.join("mercury-cli");
        fs::write(&exe, "fixture")?;
        let other = root.join("elsewhere");
        assert_eq!(link_for(&exe, other.as_os_str()), "mercury-cli");
        assert!(!bin.join("mercury").exists());
        fs::write(root.join(".crates2.json"), "{}")?;
        assert_eq!(link_for(&exe, other.as_os_str()), "mercury");
        assert_eq!(link_for(&exe, other.as_os_str()), "mercury");
        assert_eq!(bin.join("mercury").canonicalize()?, exe);
        Ok(())
    }

    #[test]
    fn a_cargo_record_requires_the_package_and_its_binary() {
        let root = tempfile::tempdir().unwrap();
        let records = serde_json::json!({"installs":{
            "mercury-cli 0.5.0": {"bins":["other"]},
            "other 0.5.0": {"bins":[executable("mercury-cli")]}
        }});
        fs::write(root.path().join(".crates2.json"), records.to_string()).unwrap();
        assert!(channel(root.path()).is_err());
    }

    #[test]
    fn source_updates_follow_main_after_the_preview_branch_is_retired() {
        let temp = tempfile::tempdir().unwrap();
        for query in [
            "?branch=feat/mercury-terminal",
            "?branch=feat%2Fmercury-terminal",
            "?branch=main",
            "?rev=abc123",
        ] {
            let key = format!("mercury-cli 0.5.0 (git+{REPO}{query}#abc123)");
            let records =
                serde_json::json!({"installs":{(key):{"bins":[executable("mercury-cli")]}}});
            fs::write(temp.path().join(".crates2.json"), records.to_string()).unwrap();
            assert_eq!(channel(temp.path()).unwrap(), "main");
        }
    }

    #[test]
    fn development_builds_do_not_install_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".crates2.json"), "{}").unwrap();
        let bin = tmp.path().join("bin");
        assert_eq!(
            installed_root(&bin.join(executable("mercury-cli"))),
            Some(tmp.path())
        );
        assert!(installed_root(&bin.join("other")).is_none());
        assert!(installed_root(&tmp.path().join("lib").join(executable("mercury-cli"))).is_none());
        assert_eq!(link(), "mercury-cli");
    }

    #[cfg(unix)]
    #[test]
    fn link_is_repeatable_and_follows_an_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let exe = dir.join("mercury-cli");
        fs::write(&exe, "first").unwrap();
        assert!(short_link(&exe, dir.as_os_str()).unwrap());
        assert!(short_link(&exe, dir.as_os_str()).unwrap());
        fs::write(dir.join("next"), "second").unwrap();
        fs::rename(dir.join("next"), &exe).unwrap();
        assert_eq!(fs::read_to_string(dir.join("mercury")).unwrap(), "second");
    }
}
