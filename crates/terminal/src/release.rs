//! Shared by the standalone bootstrap and release builds of the terminal.
//! No Cargo, shell profile changes, administrator privileges or source fallback.
use std::{
    env, fs,
    io::{Error, Result},
    path::{Path, PathBuf},
    process::Command,
};

pub const REPO: &str = "https://github.com/itsflownium/mercury-hermes-rust-rewrite.git";
const RECORD: &str = ".mercury-terminal";

pub fn destination() -> Result<PathBuf> {
    Ok(env::home_dir()
        .ok_or_else(|| Error::other("Missing home directory"))?
        .join(".local/bin")
        .join(format!("mercury-cli{}", env::consts::EXE_SUFFIX)))
}

pub fn managed(path: &Path) -> bool {
    destination()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .as_deref()
        == Some(path)
        && path
            .parent()
            .is_some_and(|p| p.join(RECORD).join("receipt").is_file())
}

fn platform(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Ok("Linux-x86_64"),
        ("macos", "aarch64") => Ok("Darwin-arm64"),
        ("windows", "x86_64") => Ok("Windows-x86_64"),
        _ => Err(Error::other(
            "No binary for this platform. See the terminal guide for building from source.",
        )),
    }
}

fn download(name: &str, path: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--retry",
            "2",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            "--progress-bar",
            "--output",
        ])
        .arg(path)
        .arg(format!(
            "{}/releases/latest/download/{name}",
            REPO.trim_end_matches(".git")
        ))
        .status()?;
    if !status.success() {
        return Err(Error::other("Could not download the Mercury release"));
    }
    Ok(())
}

fn digest(text: &str) -> Result<&str> {
    let hash = text.split_whitespace().next().unwrap_or_default();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::other("Invalid SHA-256 checksum"));
    }
    Ok(hash)
}

fn checksum(path: &Path) -> Result<String> {
    #[cfg(windows)]
    let output = Command::new("powershell.exe")
        // Let Windows PowerShell load its own modules when launched from PowerShell 7.
        .env_remove("PSModulePath")
        .env("MERCURY_HASH_FILE", path)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-FileHash -LiteralPath $env:MERCURY_HASH_FILE -Algorithm SHA256).Hash",
        ])
        .output()?;
    #[cfg(target_os = "macos")]
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()?;
    #[cfg(not(any(windows, target_os = "macos")))]
    let output = Command::new("sha256sum").arg(path).output()?;
    if !output.status.success() {
        return Err(Error::other("Could not calculate SHA-256"));
    }
    Ok(digest(&String::from_utf8_lossy(&output.stdout))?.to_ascii_lowercase())
}

struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unpack(stage: &Path, hash: &str) -> Result<()> {
    let archive = stage.join("package.tar.gz");
    if checksum(&archive)? != hash {
        return Err(Error::other(
            "Release checksum mismatch. Installation stopped.",
        ));
    }
    let status = Command::new("tar")
        .env_remove("TAR_OPTIONS")
        .args(["-xzf"])
        .arg(&archive)
        .arg("-C")
        .arg(stage)
        .status()?;
    if !status.success() {
        return Err(Error::other("Cannot unpack Mercury"));
    }
    Ok(())
}

fn installed_hash(exe: &Path, record: &Path) -> Result<Option<String>> {
    if !exe.try_exists()? && !exe.is_symlink() && !record.try_exists()? {
        return Ok(None);
    }
    let receipt = fs::read_to_string(record.join("receipt")).map_err(|_| {
        Error::other("Existing mercury-cli is unmanaged. Move it before installing.")
    })?;
    let (package, binary) = receipt
        .split_once('\n')
        .ok_or_else(|| Error::other("Invalid installation record"))?;
    if exe.is_symlink() || record.is_symlink() || checksum(exe)? != binary {
        return Err(Error::other(
            "Installed terminal was modified. Refusing to overwrite it.",
        ));
    }
    Ok(Some(digest(package)?.to_owned()))
}

fn activate(exe: &Path, stage: &Path, record: &Path, hash: &str) -> Result<()> {
    let new = stage.join(
        exe.file_name()
            .ok_or_else(|| Error::other("Missing binary name"))?,
    );
    let notices = stage.join("Notices");
    if !notices.join("Reliquary-NOTICE").is_file() || new.is_symlink() || !new.is_file() {
        return Err(Error::other("Incomplete release package"));
    }
    let check = Command::new(&new).arg("--version").output()?;
    if !check.status.success() {
        return Err(Error::other("The new terminal failed its startup check"));
    }
    fs::write(
        notices.join("receipt"),
        format!("{hash}\n{}", checksum(&new)?),
    )?;
    let old = stage.join("old-notices");
    let updating = record.try_exists()?;
    if updating {
        fs::rename(record, &old)?;
    }
    let result = fs::rename(&notices, record).and_then(|_| replace(&new, exe, cfg!(windows)));
    if result.is_err() {
        let _ = fs::rename(record, notices);
        if updating {
            fs::rename(old, record)?;
        }
    }
    result
}

// Move the running executable aside on Windows. Other platforms rename atomically.
fn replace(new: &Path, exe: &Path, backup: bool) -> Result<()> {
    if !backup || !exe.try_exists()? {
        return fs::rename(new, exe);
    }
    let old = new.with_extension("previous");
    fs::rename(exe, &old)?;
    let result = fs::rename(new, exe);
    if result.is_err() {
        fs::rename(old, exe)?;
    }
    result
}

pub fn install() -> Result<PathBuf> {
    let asset = format!(
        "Mercury-cli-{}.tar.gz",
        platform(env::consts::OS, env::consts::ARCH)?
    );
    let exe = destination()?;
    let bin = exe
        .parent()
        .ok_or_else(|| Error::other("Missing bin directory"))?;
    fs::create_dir_all(bin)?;
    let work = bin.join(format!(".mercury-install-{}", std::process::id()));
    fs::create_dir(&work)?;
    let stage = Stage(work);
    let record = bin.join(RECORD);
    let current = installed_hash(&exe, &record)?;
    eprintln!("  ☿  Mercury  ·  Checking the latest stable release");
    let sums = stage.0.join("checksum");
    download(&format!("{asset}.sha256"), &sums)?;
    let expected = digest(&fs::read_to_string(sums)?)?.to_ascii_lowercase();
    if current.as_ref() == Some(&expected) {
        eprintln!("  ✓  Already up to date.");
        return Ok(exe);
    }
    eprintln!("     Downloading {asset}");
    download(&asset, &stage.0.join("package.tar.gz"))?;
    eprintln!("     Verifying and installing the CLI");
    unpack(&stage.0, &expected)?;
    // Recheck after the download, including a competing installation.
    if installed_hash(&exe, &record)? != current {
        return Err(Error::other("Installation changed during download"));
    }
    activate(&exe, &stage.0, &record, &expected)?;
    eprintln!("  ✓  Installed {}", exe.display());
    Ok(exe)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assets_match_published_targets() {
        for (os, arch, asset) in [
            ("linux", "x86_64", "Linux-x86_64"),
            ("windows", "x86_64", "Windows-x86_64"),
            ("macos", "aarch64", "Darwin-arm64"),
        ] {
            assert_eq!(platform(os, arch).unwrap(), asset);
        }
        assert!(platform("windows", "aarch64").is_err());
    }

    #[test]
    fn invalid_packages_never_replace_the_installed_binary() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let exe = tmp.path().join("mercury-cli");
        let record = tmp.path().join(RECORD);
        fs::write(&exe, "original")?;
        let work = tmp.path().join("work");
        {
            let stage = Stage(work.clone());
            fs::create_dir(&stage.0)?;
            fs::write(stage.0.join("package.tar.gz"), "partial")?;
            let hash = "00".repeat(32);
            assert!(
                unpack(&stage.0, &hash)
                    .unwrap_err()
                    .to_string()
                    .contains("checksum mismatch")
            );
            let new = stage.0.join("mercury-cli");
            let notices = stage.0.join("Notices");
            fs::create_dir(&notices)?;
            fs::write(&new, "new")?;
            let rejected = || {
                assert_eq!(
                    activate(&exe, &stage.0, &record, &hash)
                        .unwrap_err()
                        .to_string(),
                    "Incomplete release package"
                )
            };
            rejected();
            fs::remove_file(&new)?;
            fs::write(notices.join("Reliquary-NOTICE"), "notice")?;
            rejected();
            assert_eq!(fs::read_to_string(&exe)?, "original");
            fs::write(&new, "next")?;
            replace(&new, &exe, true)?;
            assert_eq!(
                fs::read_to_string(new.with_extension("previous"))?,
                "original"
            );
            assert!(replace(&new, &exe, true).is_err());
            assert_eq!(fs::read_to_string(&exe)?, "next");
            assert!(!new.exists());
        }
        assert!(!work.exists());
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn stable_install_uses_verified_local_archive_and_reuses_receipt() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // Scope HOME and the curl fixture to a separate test process.
        if let Some(root) = env::var_os("MERCURY_CLI_INSTALL_FIXTURE") {
            let root = PathBuf::from(root);
            let exe = root.join(".local/bin/mercury-cli");
            assert_eq!(destination()?, exe);
            assert_eq!(env::var_os("PATH"), Some(root.clone().into_os_string()));
            assert!(!managed(&exe));
            fs::create_dir_all(exe.parent().unwrap())?;
            fs::write(&exe, "unmanaged")?;
            assert!(!managed(&exe));
            fs::remove_file(&exe)?;
            assert_eq!(install()?, exe);
            assert!(managed(&exe));
            assert_eq!(fs::read(&exe)?, fs::read(root.join("mercury-cli"))?);
            fs::remove_file(root.join("Mercury-cli-Linux-x86_64.tar.gz"))?;
            assert_eq!(install()?, exe);
            fs::remove_file(root.join("Mercury-cli-Linux-x86_64.tar.gz.sha256"))?;
            assert!(install().is_err());
            assert!(managed(&exe));
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let archive = "Mercury-cli-Linux-x86_64.tar.gz";
        for (name, contents) in [
            ("mercury-cli", "#!/bin/sh\n[ \"$1\" = --version ]\n"),
            (
                "curl",
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--output" ]; then
        exec /bin/cp "$HOME/${3##*/}" "$2"
    fi
    shift
done
exit 1
"#,
            ),
        ] {
            fs::write(root.join(name), contents)?;
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755))?;
        }
        fs::create_dir(root.join("Notices"))?;
        fs::write(root.join("Notices/Reliquary-NOTICE"), "notice")?;
        assert!(
            Command::new("tar")
                .current_dir(&root)
                .args(["-czf", archive, "mercury-cli", "Notices"])
                .status()?
                .success()
        );
        fs::write(
            root.join(format!("{archive}.sha256")),
            checksum(&root.join(archive))?,
        )?;
        for tool in ["tar", "gzip", "sha256sum"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{tool}"), root.join(tool))?;
        }
        let child = Command::new(env::current_exe()?)
            .env("HOME", &root)
            .env("PATH", &root)
            .env("MERCURY_CLI_INSTALL_FIXTURE", &root)
            .arg("stable_install_uses_verified_local_archive_and_reuses_receipt")
            .status()?;
        assert!(child.success());
        assert!(root.join(".local/bin/mercury-cli").is_file());
        Ok(())
    }

    #[test]
    fn digest_requires_exactly_one_full_hash_field() {
        let hash = "a7".repeat(32);
        assert_eq!(digest(&format!("{hash}  asset")).unwrap(), hash);
        for invalid in ["", "short", &"f".repeat(65), &"g".repeat(64)] {
            assert!(digest(invalid).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn a_valid_receipt_does_not_authorize_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let exe = root.path().join("mercury-cli");
        let record = root.path().join(RECORD);
        fs::write(&exe, "binary")?;
        fs::create_dir(&record)?;
        let hash = "a7".repeat(32);
        fs::write(
            record.join("receipt"),
            format!("{hash}\n{}", checksum(&exe)?),
        )?;
        assert!(!managed(&exe));
        let linked_record = root.path().join("linked-record");
        let linked_binary = root.path().join("linked-binary");
        symlink(&record, &linked_record)?;
        symlink(&exe, &linked_binary)?;
        assert!(installed_hash(&exe, &linked_record).is_err());
        assert!(installed_hash(&linked_binary, &record).is_err());
        Ok(())
    }

    #[test]
    fn replacement_only_makes_a_backup_when_requested_and_possible() -> Result<()> {
        let root = tempfile::tempdir()?;
        let exe = root.path().join("current");
        let incoming = root.path().join("new");
        fs::write(&incoming, "first")?;
        replace(&incoming, &exe, true)?;
        assert_eq!(fs::read_to_string(&exe)?, "first");
        fs::write(&incoming, "second")?;
        replace(&incoming, &exe, false)?;
        assert_eq!(fs::read_to_string(&exe)?, "second");
        assert!(!incoming.with_extension("previous").exists());
        Ok(())
    }

    #[test]
    fn refuse_unmanaged_or_modified_installs() {
        let tmp = tempfile::tempdir().unwrap();
        let record = tmp.path().join(RECORD);
        let exe = tmp.path().join("mercury-cli");
        assert_eq!(installed_hash(&exe, &record).unwrap(), None);
        fs::write(&exe, "abc").unwrap();
        assert!(installed_hash(&exe, &record).is_err());
        fs::create_dir(&record).unwrap();
        let hash = "a7".repeat(32);
        fs::write(
            record.join("receipt"),
            format!("{hash}\n{}", checksum(&exe).unwrap()),
        )
        .unwrap();
        assert_eq!(installed_hash(&exe, &record).unwrap(), Some(hash));
        fs::write(&exe, "change").unwrap();
        assert!(installed_hash(&exe, &record).is_err());
        assert_eq!(fs::read_to_string(&exe).unwrap(), "change");
    }
}
