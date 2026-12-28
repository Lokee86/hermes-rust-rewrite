//! Settings › About › Updates. Mercury looks for a newer release when asked, or, if that was turned
//! on, at startup and every few hours while it runs. Clicking "Update now" downloads, verifies, and
//! applies the release automatically without any model calls.
use crate::i18n::tr;
use super::{Mercury, Message, Session};
use iced::Task;
use serde::{Deserialize, Serialize};
use std::{io::Write, path::PathBuf, time::Duration};

/// The repository ID survives renames. Download addresses carry the current name.
const RELEASE_API: &str = "https://api.github.com/repositories/1468454330/releases";
const OWNER: &str = "https://github.com/itsflownium/";
pub(super) const RELEASES: &str = "https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases";
const MAX_DOWNLOAD: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) enum Action {
    Check,
    /// The flag is whether the user asked, so a failed startup check stays quiet.
    Checked(bool, Result<Option<Update>, String>),
    Download,
    Downloaded(Update, Result<PathBuf, String>),
    /// Open what was downloaded and close Mercury so it can be replaced.
    #[cfg_attr(not(test), allow(dead_code))]
    Install,
    /// Download (if needed), verify, and apply the update in one step.
    UpdateNow,
    Verified(Update, PathBuf, Option<std::sync::Arc<VerifiedInstaller>>),
    AtStartup(bool),
    /// The periodic look while the app runs (only when checking automatically is on).
    Recheck,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Update {
    pub version: String,
    pub page: String,
    name: String,
    url: String,
    sha256: String,
}

impl Update {
    fn same_download(&self, other: &Self) -> bool {
        self.version == other.version && self.name == other.name
            && self.url == other.url && self.sha256 == other.sha256
    }
}

#[cfg(test)]
impl Update {
    pub(super) fn for_test(version: &str) -> Self { Self { version: version.into(), page: String::new(), name: String::new(), url: String::new(), sha256: String::new() } }
}

#[derive(Default, Serialize, Deserialize)]
struct Preferences {
    #[serde(default)]
    at_startup: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub at_startup: bool,
    pub busy: bool,
    pub update: Option<Update>,
    pub saved: Option<PathBuf>,
    pub note: Option<String>,
    /// When set by `Action::UpdateNow`, a completed download chains directly into installation.
    pub auto_install: bool,
    /// The last check finished without an error, so "You have the latest release" is a verified
    /// answer rather than the absence of one. A failed check clears it.
    pub checked: bool,
}

fn path() -> Option<PathBuf> {
    Session::default_dir().ok().map(|dir| dir.join("update-settings.json"))
}

impl State {
    pub fn open() -> Self {
        let saved: Preferences = path().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { at_startup: saved.at_startup, ..Self::default() }
    }
}

/// The build number CI stamps into a build of main (its run number); 0 for any other build.
fn build_number(value: Option<&str>) -> u64 { value.and_then(|build| build.parse().ok()).unwrap_or(0) }

/// This app's version as its release is tagged: `0.2.0`, or `0.2.0-main.57` for a build of main.
pub(super) fn current() -> String {
    match build_number(option_env!("MERCURY_BUILD")) { 0 => env!("CARGO_PKG_VERSION").to_owned(), build => format!("{}-main.{build}", env!("CARGO_PKG_VERSION")) }
}

/// `(1, 2, 3, 0)` from `v1.2.3`, `(1, 2, 3, 57)` from `v1.2.3-main.57`: a build of main orders by
/// its run number after the release of the same version. Any other suffix (an rc) is not offered.
fn version(text: &str) -> Option<(u64, u64, u64, u64)> {
    // The selected tag is also part of a local filename. Check the full
    // tag before dropping build metadata for version comparisons.
    if !text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+')) {
        return None;
    }
    let text = text.trim_start_matches('v').split('+').next()?;
    let (core, suffix) = text.split_once('-').map_or((text, None), |(core, suffix)| (core, Some(suffix)));
    let build = match suffix { None => 0, Some(suffix) => suffix.strip_prefix("main.")?.parse::<std::num::NonZeroU64>().ok()?.get() };
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let found = (parts.next()??, parts.next()??, parts.next()??, build);
    parts.next().is_none().then_some(found)
}

/// The file to offer on this system.
fn asset_name() -> Option<&'static str> {
    platform_asset(std::env::consts::OS, std::env::consts::ARCH)
}

fn platform_asset(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("macos", "aarch64") => "Mercury-macOS.dmg",
        ("windows", "x86_64") => "Mercury-windows-AMD64-setup.exe",
        ("linux", "x86_64") => "Mercury-linux-x86_64.tar.gz",
        _ => return None,
    })
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    prerelease: bool,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>`, computed by GitHub on upload.
    digest: Option<String>,
}

/// The release list is fetched by repository ID. Take the current name from
/// its GitHub page so repository renames continue to work.
fn release_root(page: &str, tag: &str) -> Option<String> {
    let path = page.strip_prefix(OWNER)?;
    let (repo, rest) = path.split_once('/')?;
    if matches!(repo, "" | "." | "..")
        || !repo.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || rest != format!("releases/tag/{tag}")
    {
        return None;
    }
    Some(format!("{OWNER}{repo}/releases"))
}

impl Release {
    fn channel_version(&self, main: bool) -> Option<(u64, u64, u64, u64)> {
        if self.draft {
            return None;
        }
        let key = version(&self.tag_name)?;
        let eligible = if key.3 == 0 { !self.prerelease } else { main };
        eligible.then_some(key)
    }
}

fn newer(release: Release, current: &str, wanted: &str) -> Option<Update> {
    let root = release_root(&release.html_url, &release.tag_name)?;
    let current_version = version(current)?;
    let release_version = release.channel_version(current_version.3 > 0)?;
    if release_version <= current_version {
        return None;
    }
    let legacy = wanted.strip_prefix("Mercury-").map(|suffix| format!("Hermes-{suffix}"));
    let (name, url, sha256) = [Some(wanted), legacy.as_deref()].into_iter().flatten().find_map(|name| {
        let asset = release.assets.iter().find(|asset| asset.name == name)?;
        let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?.to_ascii_lowercase();
        let valid = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && asset.browser_download_url == format!("{root}/download/{}/{name}", release.tag_name);
        valid.then(|| (asset.name.clone(), asset.browser_download_url.clone(), sha256))
    }).unwrap_or_default();
    Some(Update { version: release.tag_name.trim_start_matches('v').to_owned(), page: release.html_url, name, url, sha256 })
}

fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder().user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"))).connect_timeout(Duration::from_secs(15)).read_timeout(Duration::from_secs(60)).build()
}

async fn check() -> Result<Option<Update>, String> {
    check_for(RELEASE_API, &current()).await
}

async fn check_for(api: &str, current: &str) -> Result<Option<Update>, String> {
    // Scheduled builds can fill the entire first page between stable releases.
    let main = version(current).is_some_and(|key| key.3 > 0);
    let path = if main { "?per_page=30" } else { "/latest" };
    let response = client().map_err(|e| e.to_string())?.get(format!("{api}{path}")).header("accept", "application/vnd.github+json").send().await
        .map_err(|_| tr("Could not reach GitHub to look for updates.").to_owned())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(crate::tr_format!("GitHub answered {} when asked for updates.", "检查更新时 GitHub 返回了 {}。", "檢查更新時 GitHub 傳回了 {}。", response.status()));
    }
    let candidate = if main {
        response.json::<Vec<Release>>().await.map(|list| newest(list, current))
    } else {
        response.json::<Release>().await.map(Some)
    }.map_err(|_| tr("The release information could not be read.").to_owned())?;
    Ok(candidate.and_then(|release| newer(release, current, asset_name().unwrap_or_default())))
}

/// The newest published release on this build's channel, by version and then build. A release
/// install is offered releases only; a build of main also follows the scheduled `-main.<run>`
/// builds.
fn newest(releases: Vec<Release>, current: &str) -> Option<Release> {
    let main = version(current)?.3 > 0;
    releases.into_iter().filter_map(|release| Some((release.channel_version(main)?, release)))
        .max_by_key(|(key, _)| *key).map(|(_, release)| release)
}

/// Where downloaded updates are saved: the person's Downloads folder, else their home folder.
fn downloads() -> Result<PathBuf, String> {
    let dirs = directories::UserDirs::new().ok_or(tr("No Downloads folder was found."))?;
    Ok(dirs.download_dir().unwrap_or_else(|| dirs.home_dir()).to_path_buf())
}

async fn download(update: Update, folder: PathBuf) -> Result<PathBuf, String> {
    let mut response = client().map_err(|e| e.to_string())?.get(&update.url).send().await.and_then(reqwest::Response::error_for_status)
        .map_err(|_| tr("The update could not be downloaded.").to_owned())?;
    let mut file = tempfile::NamedTempFile::new_in(&folder).map_err(|e| e.to_string())?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(|_| tr("The download was interrupted.").to_owned())? {
        size += chunk.len() as u64;
        if size > MAX_DOWNLOAD {
            return Err(tr("The download is larger than expected.").into());
        }
        hash.update(&chunk);
        file.write_all(&chunk).map_err(|e| e.to_string())?;
    }
    let found: String = hash.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    if found != update.sha256 {
        return Err(tr("The download does not match the published checksum, so it was discarded.").into());
    }
    let target = folder.join(format!("{}-{}", update.version, update.name));
    file.persist(&target).map_err(|e| e.error.to_string())?;
    Ok(target)
}

/// Keep the checked file open until the platform receives the request.
#[derive(Debug)]
pub(super) struct VerifiedInstaller {
    file: std::fs::File,
    initial: std::fs::Metadata,
    #[cfg(target_os = "linux")]
    archive: std::fs::File,
}

impl VerifiedInstaller {
    fn read(path: &std::path::Path, update: &Update, limit: u64) -> Option<Self> {
        use std::io::Read;

        let expected = format!("{}-{}", update.version, update.name);
        if path.file_name()? != std::ffi::OsStr::new(&expected) {
            return None;
        }
        let initial = std::fs::symlink_metadata(path).ok()?;
        if !initial.is_file() || initial.len() > limit {
            return None;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_SHARE_READ excludes writers and replacement until launch.
            options.share_mode(1);
        }
        let mut file = options.open(path).ok()?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = [0; 65_536];
        // Copy exactly the hashed bytes to a private file for tar. Never reopen Downloads.
        #[cfg(target_os = "linux")]
        let mut archive = tempfile::tempfile().ok()?;
        let mut reader = (&mut file).take(initial.len());
        loop {
            let bytes = reader.read(&mut buffer).ok()?;
            if bytes == 0 { break; }
            hash.update(&buffer[..bytes]);
            #[cfg(target_os = "linux")]
            std::io::Write::write_all(&mut archive, &buffer[..bytes]).ok()?;
        }
        let found: String = hash.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
        if found != update.sha256 { return None; }
        #[cfg(target_os = "linux")]
        std::io::Seek::rewind(&mut archive).ok()?;
        Some(Self {
            file, initial,
            #[cfg(target_os = "linux")]
            archive,
        })
    }

    fn still_selected(&self, path: &std::path::Path) -> bool {
        let Ok(current) = std::fs::symlink_metadata(path) else { return false };
        let Ok(handle) = self.file.metadata() else { return false };
        [handle, current].iter().all(|entry| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if entry.dev() != self.initial.dev() || entry.ino() != self.initial.ino() {
                    return false;
                }
            }
            entry.is_file() && entry.len() == self.initial.len()
                && entry.modified().ok() == self.initial.modified().ok()
        })
    }
}

fn install(app: &mut Mercury) -> Task<Message> {
    let state = &mut app.updates;
    let (Some(selected), Some(path)) = (state.update.clone(), state.saved.clone()) else {
        return Task::none();
    };
    if app.running || !app.approvals.is_empty() {
        state.note = Some(tr("Wait for the current response, or stop it, before installing.").into());
        return Task::none();
    }
    state.busy = true;
    Task::perform(async move {
        let candidate = selected.clone();
        let input = path.clone();
        let verified = tokio::task::spawn_blocking(move || VerifiedInstaller::read(&input, &candidate, MAX_DOWNLOAD))
            .await.ok().flatten().map(std::sync::Arc::new);
        Action::Verified(selected, path, verified)
    }, Message::Updates)
}

fn finish_install(
    app: &mut Mercury,
    selected: Update,
    path: PathBuf,
    verified: Option<std::sync::Arc<VerifiedInstaller>>,
    open: impl FnOnce(&std::path::Path, &VerifiedInstaller) -> std::io::Result<bool>,
) -> Task<Message> {
    let state = &mut app.updates;
    if state.saved.as_ref() != Some(&path)
        || !state.update.as_ref().is_some_and(|known| known.same_download(&selected))
    {
        return Task::none();
    }
    state.busy = false;
    let Some(checked) = verified.filter(|checked| checked.still_selected(&path)) else {
        state.saved = None;
        state.note = Some(crate::tr_format!(
            "The saved update could not be verified. Download it again.",
            "无法验证已保存的更新。请重新下载。",
            "無法驗證已儲存的更新。請重新下載。"
        ));
        return Task::none();
    };
    // A response or approval may have started while hashing a large file.
    if app.running || !app.approvals.is_empty() {
        state.note = Some(tr("Wait for the current response, or stop it, before installing.").into());
        return Task::none();
    }
    match open(&path, &checked) {
        Ok(true) => { app.finish_recovery(); iced::exit() }
        Ok(false) => Task::none(),
        Err(error) => {
            state.note = Some(crate::tr_format!("Could not open {}: {error}", "无法打开 {}：{error}", "無法開啟 {}：{error}", path.display()));
            Task::none()
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_shared_linux_prefix(root: &std::path::Path) -> bool {
    if matches!(
        root.to_str(),
        Some("/" | "/usr" | "/usr/local" | "/opt")
    ) {
        return true;
    }
    if let Some(base) = directories::BaseDirs::new() {
        if let Ok(home) = std::fs::canonicalize(base.home_dir())
            && root == home
        {
            return true;
        }
        if let Some(local_root) = base.data_local_dir().parent()
            && let Ok(local_root) = std::fs::canonicalize(local_root)
            && root == local_root
        {
            return true;
        }
    }
    false
}

/// Returns the install root only when `exe` lives inside a dedicated, verified per-user
/// Mercury bundle (`<root>/bin/mercury` with only Mercury bundle directories/binaries).
/// Refuses shared prefixes like `~/.local`, `/usr`, or `/usr/local`.
#[cfg(any(target_os = "linux", test))]
fn linux_install_root(exe: &std::path::Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(exe).ok()?;
    if canonical.file_name()? != std::ffi::OsStr::new("mercury") {
        return None;
    }
    let bin_dir = canonical.parent()?;
    if bin_dir.file_name()? != std::ffi::OsStr::new("bin") {
        return None;
    }
    let root = bin_dir.parent()?.to_path_buf();
    if is_shared_linux_prefix(&root) {
        return None;
    }
    // Every top-level entry in the bundle must belong to Mercury's archive layout.
    let top_entries = std::fs::read_dir(&root).ok()?;
    for entry in top_entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !matches!(name.to_str(), Some("bin" | "lib" | "share")) {
            return None;
        }
    }
    // Every entry in `bin/` must be a Mercury executable/symlink (never a shared bin dir).
    let bin_entries = std::fs::read_dir(bin_dir).ok()?;
    for entry in bin_entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !matches!(name.to_str(), Some("mercury" | "mercury-python-host")) {
            return None;
        }
    }
    // Require a Mercury bundle marker so a bare folder with only `bin/mercury` is not replaced.
    let has_marker = root.join("share/applications/io.github.itsflownium.mercury.desktop").is_file()
        || root.join("share/licenses/mercury").is_dir()
        || root.join("bin/mercury-python-host").is_file();
    has_marker.then_some(root)
}

#[cfg(any(target_os = "linux", test))]
fn is_writable_dir(dir: &std::path::Path) -> bool {
    tempfile::NamedTempFile::new_in(dir).is_ok()
}

#[cfg(any(target_os = "linux", test))]
fn refresh_linux_desktop_integration(install_root: &std::path::Path, data: &std::path::Path) {
    let desktop_src = install_root.join("share/applications/io.github.itsflownium.mercury.desktop");
    if desktop_src.is_file() {
        let apps_dir = data.join("applications");
        if std::fs::create_dir_all(&apps_dir).is_ok() {
            let _ = std::fs::copy(&desktop_src, apps_dir.join("io.github.itsflownium.mercury.desktop"));
            let _ = std::process::Command::new("update-desktop-database")
                .arg(&apps_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    let icon_src = install_root.join("share/icons/hicolor/512x512/apps/io.github.itsflownium.mercury.png");
    if icon_src.is_file() {
        let icons_dir = data.join("icons/hicolor/512x512/apps");
        if std::fs::create_dir_all(&icons_dir).is_ok() {
            let _ = std::fs::copy(&icon_src, icons_dir.join("io.github.itsflownium.mercury.png"));
        }
    }
}

#[cfg(target_os = "linux")]
fn atomic_exchange_dirs(a: &std::path::Path, b: &std::path::Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?;
    Ok(())
}

/// Extract a verified Linux release `.tar.gz` directly from the verified open file handle into a
/// sibling staging folder, sanity-check `Mercury/bin/mercury --version`, atomically exchange it
/// with `install_root` via `renameat2(RENAME_EXCHANGE)`, and preserve the prior install.
#[cfg(target_os = "linux")]
fn apply_linux_archive(
    verified_file: &std::fs::File,
    install_root: &std::path::Path,
) -> std::io::Result<(PathBuf, PathBuf)> {
    use std::io::{Error, ErrorKind, Seek, SeekFrom};
    use std::process::{Command, Stdio};

    let parent = install_root
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Install root has no parent directory"))?;
    if !is_writable_dir(parent) || !is_writable_dir(install_root) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "Mercury install directory is not writable by the current user",
        ));
    }

    let stage = tempfile::Builder::new()
        .prefix(".mercury-previous-")
        .tempdir_in(parent)?;
    let mut reader = verified_file.try_clone()?;
    reader.seek(SeekFrom::Start(0))?;
    let extract = Command::new("tar")
        .arg("-xz")
        .arg("-C")
        .arg(stage.path())
        .stdin(Stdio::from(reader))
        .status()?;
    if !extract.success() {
        return Err(Error::other(format!("Failed to extract update archive (tar exited with {extract})")));
    }

    let staged_root = stage.path().join("Mercury");
    let staged_exe = staged_root.join("bin").join("mercury");
    let meta = std::fs::symlink_metadata(&staged_exe)?;
    if !meta.is_file() || !std::fs::symlink_metadata(&staged_root)?.is_dir()
        || !std::fs::symlink_metadata(staged_root.join("bin"))?.is_dir()
        || !staged_root.join("share/applications/io.github.itsflownium.mercury.desktop").is_file()
    {
        return Err(Error::new(ErrorKind::InvalidData, "Update archive does not contain a valid Mercury binary"));
    }
    let check = Command::new(&staged_exe).arg("--version").output()?;
    if !check.status.success() {
        return Err(Error::other(format!(
            "Updated Mercury binary failed verification ({})",
            check.status
        )));
    }

    // Single atomic kernel exchange: install_root receives the new bundle while staged_root
    // receives the prior install with zero gap and no rollback window.
    atomic_exchange_dirs(&staged_root, install_root)?;
    let preserved = stage.keep().join("Mercury");
    #[cfg(not(test))]
    if let Some(base) = directories::BaseDirs::new() {
        refresh_linux_desktop_integration(install_root, base.data_local_dir());
    }
    Ok((install_root.join("bin").join("mercury"), preserved))
}

#[cfg(target_os = "linux")]
fn spawn_linux_relaunch(old_pid: u32, new_exe: &std::path::Path) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    // Wait briefly for the current process to exit and release its single-instance lock,
    // then exec the newly installed Mercury binary.
    Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"old="$1"; exe="$2"; i=0; while kill -0 "$old" 2>/dev/null && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i+1)); done; exec "$exe""#)
        .arg("_")
        .arg(old_pid.to_string())
        .arg(new_exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn try_linux_update(archive: &std::fs::File, root: &std::path::Path, pid: u32) -> std::io::Result<bool> {
    match apply_linux_archive(archive, root) {
        Ok((new_exe, _)) => {
            spawn_linux_relaunch(pid, &new_exe)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(error) => Err(error),
    }
}

/// Start the downloaded installer or apply the verified archive. Returns whether Mercury must close.
fn open_installer(path: &std::path::Path, verified: &VerifiedInstaller) -> std::io::Result<bool> {
    use std::process::Command;
    let _ = verified;
    if cfg!(windows) {
        // The installer shows its own window rather than running silently, so the person sees what
        // is being installed (its publisher included) before it changes anything.
        Command::new(path).arg("/CLOSEAPPLICATIONS").spawn()?;
        return Ok(true);
    }
    if cfg!(target_os = "macos") {
        // Shows Mercury beside the Applications folder.
        Command::new("/usr/bin/open").arg(path).spawn()?;
        return Ok(true);
    }
    #[cfg(target_os = "linux")]
    if let Ok(exe) = std::env::current_exe()
        && let Some(root) = linux_install_root(&exe)
        && let Some(home) = directories::BaseDirs::new().and_then(|dirs| dirs.home_dir().canonicalize().ok())
        && root.starts_with(home)
    {
        if try_linux_update(&verified.archive, &root, std::process::id())? {
            return Ok(true);
        }
    }
    // System-managed or non-standard Linux install: open the download folder.
    Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()?;
    Ok(false)
}

fn start_download(app: &mut Mercury) -> Task<Message> {
    let state = &mut app.updates;
    let Some(found) = state.update.clone() else {
        state.auto_install = false;
        return Task::none();
    };
    if found.url.is_empty() {
        state.auto_install = false;
        return Task::done(Message::Link(found.page));
    }
    (state.busy, state.note) = (true, Some(tr("Downloading…").into()));
    let folder = match downloads() {
        Ok(folder) => folder,
        Err(error) => {
            (state.busy, state.auto_install, state.note) = (false, false, Some(error));
            return Task::none();
        }
    };
    let selected = found.clone();
    Task::perform(download(found, folder), move |result| {
        Message::Updates(Action::Downloaded(selected.clone(), result))
    })
}

/// How often a running app looks again when checking automatically.
pub(super) const RECHECK: Duration = Duration::from_secs(6 * 60 * 60);

pub(super) fn at_startup(app: &mut Mercury) -> Task<Message> {
    update(app, Action::Recheck)
}

fn apply_check(app: &mut Mercury, asked: bool, result: Result<Option<Update>, String>) {
    let state = &mut app.updates;
    state.busy = false;
    // A check that failed proves nothing about this build, so it cannot leave a verified
    // answer standing.
    state.checked = result.is_ok();
    match result {
        Ok(Some(update)) => {
            let text = crate::tr_format!("Mercury {} is available.", "Mercury {} 已发布。", "Mercury {} 已發佈。", update.version);
            // A periodic look that finds the same release again says nothing new.
            let fresh = state.update.as_ref().is_none_or(|known| known.version != update.version);
            if !state.update.as_ref().is_some_and(|known| known.same_download(&update)) {
                state.saved = None;
            }
            state.note = Some(text.clone());
            state.update = Some(update);
            if !asked && fresh { app.note(crate::tr_format!("{text} See Settings › About.", "{text} 请查看设置 › 关于。", "{text} 請查看設定 › 關於。")); }
        }
        Ok(None) => {
            state.update = None;
            state.saved = None;
            if asked { state.note = Some(tr("You have the latest release.").into()); }
        }
        Err(error) if asked => state.note = Some(error),
        _ => {}
    }
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let state = &mut app.updates;
    match action {
        Action::Check if !state.busy => {
            (state.busy, state.note) = (true, None);
            return Task::perform(check(), |result| Message::Updates(Action::Checked(true, result)));
        }
        Action::Recheck if state.at_startup && !state.busy && state.saved.is_none() => {
            state.busy = true;
            return Task::perform(check(), |result| Message::Updates(Action::Checked(false, result)));
        }
        Action::Checked(asked, result) => apply_check(app, asked, result),
        Action::Download if !state.busy => {
            state.auto_install = false;
            return start_download(app);
        }
        Action::UpdateNow if !state.busy => {
            if app.running || !app.approvals.is_empty() {
                app.updates.note = Some(tr("Wait for the current response, or stop it, before installing.").into());
                return Task::none();
            }
            if app.updates.saved.is_some() {
                app.updates.auto_install = false;
                return install(app);
            }
            app.updates.auto_install = true;
            return start_download(app);
        }
        Action::Downloaded(selected, result) => {
            if !state.update.as_ref().is_some_and(|known| known.same_download(&selected)) {
                return Task::none();
            }
            state.busy = false;
            let auto_install = std::mem::take(&mut state.auto_install);
            match result {
                Ok(path) => {
                    state.note = Some(crate::tr_format!("Saved and verified: {}.", "已保存并验证：{}。", "已儲存並驗證：{}。", path.display()));
                    state.saved = Some(path);
                    if auto_install {
                        return install(app);
                    }
                }
                Err(error) => state.note = Some(error),
            }
        }
        Action::Install if !state.busy => {
            state.auto_install = false;
            return install(app);
        }
        Action::Verified(selected, path, verified) => return finish_install(app, selected, path, verified, open_installer),
        Action::AtStartup(on) => {
            state.at_startup = on;
            let saved = path().ok_or(tr("No data folder").to_owned()).and_then(|path| {
                let folder = path.parent().ok_or(tr("No data folder"))?;
                std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
                let file = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
                serde_json::to_writer(file.as_file(), &Preferences { at_startup: on }).map_err(|e| e.to_string())?;
                file.persist(path).map(|_| ()).map_err(|e| e.error.to_string())
            });
            if let Err(error) = saved { state.note = Some(error); }
        }
        _ => {}
    }
    Task::none()
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_integration_refreshes_the_launcher_and_icon_in_the_selected_data_directory() {
        let bundle = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let files = ["applications/io.github.itsflownium.mercury.desktop", "icons/hicolor/512x512/apps/io.github.itsflownium.mercury.png"];
        for name in files {
            let path = bundle.path().join("share").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
        }
        refresh_linux_desktop_integration(bundle.path(), data.path());
        for name in files {
            assert_eq!(std::fs::read_to_string(data.path().join(name)).unwrap(), name);
        }
    }

    #[test]
    fn a_background_failure_preserves_the_last_note_and_allows_a_manual_download() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.updates.note = Some("previous".into());
            let _ = update(&mut app, Action::Checked(false, Err("offline".into())));
            assert_eq!(app.updates.note.as_deref(), Some("previous"));
            app.updates.update = Some(offered_update());
            let manual = update(&mut app, Action::Download);
            assert!(iced_runtime::task::into_stream(manual).is_some());
            assert!(app.updates.busy && !app.updates.auto_install);
        });
    }

    #[test]
    fn repeated_manual_checks_share_the_pending_request() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = super::Mercury::new();
            app.updates.busy = false;
            let pending = super::update(&mut app, super::Action::Check);
            assert!(iced_runtime::task::into_stream(pending).is_some());
            let repeat = super::update(&mut app, super::Action::Check);
            assert!(iced_runtime::task::into_stream(repeat).is_none());
        });
    }

    use super::*;

    fn offered_update() -> Update {
        Update {
            version: "0.2.0-main.58".into(),
            page: RELEASES.into(),
            name: "installer.bin".into(),
            url: format!("{RELEASES}/download/v0.2.0-main.58/installer.bin"),
            sha256: "a".repeat(64),
        }
    }

    fn downloaded(folder: &std::path::Path, bytes: &[u8]) -> (Update, PathBuf) {
        let mut selected = offered_update();
        selected.sha256 = ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let path = folder.join(format!("{}-{}", selected.version, selected.name));
        std::fs::write(&path, bytes).unwrap();
        (selected, path)
    }

    #[test]
    fn opening_rechecks_the_saved_filename_type_size_and_digest() {
        let folder = tempfile::tempdir().unwrap();
        let bytes = vec![17; 128 * 1024 + 1];
        let (selected, path) = downloaded(folder.path(), &bytes);
        let limit = bytes.len() as u64;
        assert!(VerifiedInstaller::read(&path, &selected, limit - 1).is_none());
        let checked = VerifiedInstaller::read(&path, &selected, limit).unwrap();
        assert!(checked.still_selected(&path));
        assert!(!checked.still_selected(&folder.path().join("missing")));
        // A failed OS handoff must never tell Mercury to exit. NUL prevents any
        // real launcher from running, including the Linux download-folder fallback.
        assert!(open_installer(std::path::Path::new("invalid\0folder/file"), &checked).is_err());
        drop(checked);

        let other = folder.path().join("old-installer");
        std::fs::rename(&path, &other).unwrap();
        assert!(VerifiedInstaller::read(&path, &selected, limit).is_none());
        assert!(VerifiedInstaller::read(&other, &selected, limit).is_none());
        #[cfg(unix)]
        {
            let (tiny, link) = downloaded(folder.path(), b"x");
            std::fs::rename(&link, folder.path().join("target")).unwrap();
            std::os::unix::fs::symlink("target", &link).unwrap();
            assert!(VerifiedInstaller::read(&link, &tiny, limit).is_none());
            std::fs::remove_file(&link).unwrap();
        }
        let mut changed = bytes;
        *changed.last_mut().unwrap() ^= 1;
        std::fs::write(&path, changed).unwrap();
        assert!(VerifiedInstaller::read(&path, &selected, limit).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn editing_the_verified_file_invalidates_the_handoff() {
        let folder = tempfile::tempdir().unwrap();
        let (selected, path) = downloaded(folder.path(), b"original");
        let first = VerifiedInstaller::read(&path, &selected, MAX_DOWNLOAD).unwrap();
        let original_time = first.initial.modified().unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(7).unwrap();
        file.set_modified(original_time).unwrap();
        assert!(!first.still_selected(&path));
        std::fs::write(&path, b"replaced").unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(100)).unwrap();
        assert!(!first.still_selected(&path));
    }

    #[cfg(unix)]
    #[test]
    fn replacing_an_unchanged_installer_on_the_same_device_invalidates_the_handoff() {
        use std::os::unix::fs::MetadataExt;

        let folder = tempfile::tempdir().unwrap();
        let (selected, path) = downloaded(folder.path(), b"original");
        // Set whole seconds on both files even on filesystems with coarse timestamps.
        let stamp = std::time::UNIX_EPOCH + Duration::from_secs(946_684_800);
        let set_time = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        };
        set_time();
        let checked = VerifiedInstaller::read(&path, &selected, MAX_DOWNLOAD).unwrap();
        assert!(checked.still_selected(&path));

        let old = folder.path().join("old");
        std::fs::rename(&path, &old).unwrap();
        std::fs::write(&path, b"replaced").unwrap();
        set_time();
        let handle = checked.file.metadata().unwrap();
        let replacement = std::fs::symlink_metadata(&path).unwrap();
        for entry in [&handle, &replacement] {
            assert!(entry.is_file());
            assert_eq!(entry.len(), checked.initial.len());
            assert_eq!(entry.modified().unwrap(), checked.initial.modified().unwrap());
            assert_eq!(entry.dev(), checked.initial.dev());
        }
        assert_eq!(handle.ino(), checked.initial.ino());
        assert_ne!(replacement.ino(), checked.initial.ino());
        assert!(checked.still_selected(&old));
        assert!(!checked.still_selected(&path));
    }

    #[test]
    fn an_installer_handoff_is_a_deliberate_exit() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let (selected, path) = downloaded(folder.path(), b"candidate");
            let verified = std::sync::Arc::new(VerifiedInstaller::read(&path, &selected, MAX_DOWNLOAD).unwrap());
            app.updates.update = Some(selected.clone());
            app.updates.saved = Some(path.clone());
            let root = app.library.as_ref().unwrap().root().to_owned();
            crate::HANDOFF_PRIMARY.store(true, std::sync::atomic::Ordering::Relaxed);
            crate::recovery::begin(&root);
            let _ = finish_install(&mut app, selected, path, Some(verified), |_, _| Ok(true));
            assert_eq!(crate::recovery::begin(&root), None, "the installer handoff clears the running record");
            crate::recovery::noticed(&root);
            crate::recovery::finished(&root);
            crate::HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }

    #[test]
    fn installation_checks_pending_work_again_before_handoff() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let (selected, path) = downloaded(folder.path(), b"candidate");
            let verify = || std::sync::Arc::new(VerifiedInstaller::read(&path, &selected, MAX_DOWNLOAD).unwrap());
            let refuse = |_: &std::path::Path, _: &VerifiedInstaller| panic!("an unapproved installer was opened");
            app.updates.update = Some(selected.clone());
            app.updates.saved = Some(path.clone());
            app.approvals.push(crate::Approval {
                call: mercury_engine::ToolCall { id: "one".into(), name: "read_file".into(), arguments: "{}".into() },
                generation: 1,
            });
            assert!(iced_runtime::task::into_stream(install(&mut app)).is_none());
            assert!(!app.updates.busy);
            let pending = std::mem::take(&mut app.approvals);
            let started = update(&mut app, Action::Install);
            let mut stream = iced_runtime::task::into_stream(started).unwrap();
            assert!(app.updates.busy);
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Install)).is_none());

            // Exercise the blocking checksum task without launching an installer.
            use iced::futures::StreamExt;
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let Some(iced_runtime::Action::Output(Message::Updates(Action::Verified(
                offered, saved, Some(file)
            )))) = runtime.block_on(stream.next()) else { panic!("missing verification result") };
            assert_eq!(offered, selected);
            assert_eq!(saved, path);

            let mut old = selected.clone();
            old.sha256 = "b".repeat(64);
            let _ = finish_install(&mut app, old, path.clone(), None, refuse);
            assert!(app.updates.busy);
            let _ = finish_install(&mut app, selected.clone(), folder.path().join("different"), None, refuse);
            assert!(app.updates.busy);
            app.approvals = pending;
            let _ = finish_install(&mut app, offered, saved, Some(file), refuse);
            assert!(!app.updates.busy && app.updates.saved.is_some());
            assert!(app.updates.note.as_deref().unwrap().contains("Wait for the current response"));
            app.approvals.clear();
            app.running = true;
            let _ = finish_install(&mut app, selected.clone(), path.clone(), Some(verify()), refuse);
            assert!(!app.updates.busy && app.updates.saved.is_some());
            app.running = false;

            let mut opened = false;
            let _ = finish_install(&mut app, selected.clone(), path.clone(), Some(verify()), |chosen, _| {
                assert_eq!(chosen, path);
                opened = true;
                Ok(false)
            });
            assert!(opened);
            let _ = update(&mut app, Action::Verified(selected, path.clone(), None));
            assert!(app.updates.saved.is_none() && !app.updates.busy);
            assert!(app.updates.note.as_deref().unwrap().contains("Download it again"));
            assert!(path.is_file());
        });
    }

    #[test]
    fn a_verified_installer_survives_failed_and_unchanged_rechecks() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let offered = offered_update();
            let file = tempfile::NamedTempFile::new_in(app.library.as_ref().unwrap().root()).unwrap();
            let saved = file.path().to_owned();
            app.updates.at_startup = true;
            let _ = at_startup(&mut app);
            assert!(app.updates.busy, "an automatic check reserves the update state");
            let _ = update(&mut app, Action::Checked(true, Ok(Some(offered.clone()))));
            let _ = update(&mut app, Action::Downloaded(offered.clone(), Ok(saved.clone())));

            let _ = update(&mut app, Action::Check);
            assert!(app.updates.busy);
            assert_eq!(app.updates.saved.as_ref(), Some(&saved), "checking retains the installer");
            let _ = update(&mut app, Action::Checked(true, Err("offline".into())));
            assert_eq!(app.updates.saved.as_ref(), Some(&saved));
            assert_eq!(app.updates.note.as_deref(), Some("offline"));

            let _ = update(&mut app, Action::Check);
            let _ = update(&mut app, Action::Checked(true, Ok(Some(offered.clone()))));
            assert_eq!(app.updates.saved.as_ref(), Some(&saved), "the same release needs no new download");
            let mut new_page = offered;
            new_page.page.push_str("/notes");
            let _ = update(&mut app, Action::Checked(true, Ok(Some(new_page))));
            assert_eq!(app.updates.saved.as_ref(), Some(&saved), "release notes do not change the verified file");
            app.running = true;
            let _ = update(&mut app, Action::Install);
            assert!(app.updates.note.as_deref().unwrap().contains("Wait for the current response"),
                "the retained installer still reaches the normal installation guard");
            assert!(file.path().exists());
            let _ = update(&mut app, Action::Checked(true, Ok(None)));
            assert!(app.updates.update.is_none() && app.updates.saved.is_none(),
                "a release that is no longer offered must not remain installable");
            assert!(file.path().exists(), "rechecking never deletes a downloaded file");
        });
    }

    #[test]
    fn a_different_release_or_asset_requires_its_own_verified_download() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let offered = offered_update();
            let folder = tempfile::tempdir().unwrap();
            let old_path = folder.path().join("old-installer");
            let new_path = folder.path().join("new-installer");
            for changed in [
                Update { version: "0.2.0-main.59".into(), ..offered.clone() },
                Update { name: "other-installer.bin".into(), ..offered.clone() },
                Update { url: format!("{}/replacement", offered.url), ..offered.clone() },
                Update { sha256: "b".repeat(64), ..offered.clone() },
            ] {
                app.updates = State::default();
                let _ = update(&mut app, Action::Checked(true, Ok(Some(offered.clone()))));
                let _ = update(&mut app, Action::Downloaded(offered.clone(), Ok(old_path.clone())));
                let _ = update(&mut app, Action::Check);
                let _ = update(&mut app, Action::Checked(true, Ok(Some(changed.clone()))));
                assert!(app.updates.saved.is_none(), "a changed download cannot reuse the old installer");

                app.updates.busy = true;
                let _ = update(&mut app, Action::Downloaded(offered.clone(), Ok(old_path.clone())));
                assert!(app.updates.saved.is_none(), "a late old download cannot restore the stale installer");
                assert!(app.updates.busy, "the old result does not unlock a newer download");
                let _ = update(&mut app, Action::Downloaded(changed, Ok(new_path.clone())));
                assert_eq!(app.updates.saved.as_ref(), Some(&new_path));
                assert!(!app.updates.busy);
            }
        });
    }

    #[test]
    fn build_number_matches_the_compiled_version() {
        assert_eq!(build_number(None), 0);
        assert_eq!(build_number(Some("0")), 0);
        assert_eq!(build_number(Some("57")), 57);
        let build = build_number(option_env!("MERCURY_BUILD"));
        assert_eq!(version(&current()).unwrap().3, build);
    }

    #[test]
    fn select_the_exact_installer_for_each_supported_platform() {
        assert_eq!(platform_asset("macos", "aarch64"), Some("Mercury-macOS.dmg"));
        assert_eq!(platform_asset("windows", "x86_64"), Some("Mercury-windows-AMD64-setup.exe"));
        assert_eq!(platform_asset("linux", "x86_64"), Some("Mercury-linux-x86_64.tar.gz"));
        assert_eq!(platform_asset("macos", "x86_64"), None);
        assert_eq!(platform_asset("freebsd", "x86_64"), None);
    }

    #[test]
    fn a_release_only_offers_the_installer_for_this_machine() {
        let digest = "b".repeat(64);
        let mut build = release("v0.2.0", &format!("sha256:{digest}"), &format!("{RELEASES}/download/v0.2.0/Mercury-macOS.dmg"));
        for name in ["Mercury-windows-AMD64-setup.exe", "Mercury-linux-x86_64.tar.gz"] {
            build.assets.push(Asset {
                name: name.into(), digest: Some(format!("sha256:{digest}")),
                browser_download_url: format!("{RELEASES}/download/v0.2.0/{name}"),
            });
        }
        let wanted = asset_name().unwrap_or_default();
        let found = newer(build, "0.1.0", wanted).unwrap();
        if let Some(expected) = platform_asset(std::env::consts::OS, std::env::consts::ARCH) {
            assert_eq!(found.name, expected);
            assert_eq!(found.url, format!("{RELEASES}/download/v0.2.0/{wanted}"));
            assert_eq!(found.sha256, digest);
        } else {
            assert!(found.url.is_empty());
        }
    }

    fn release(tag: &str, digest: &str, url: &str) -> Release {
        serde_json::from_value(serde_json::json!({"tag_name":tag,"prerelease":tag.contains("-main."),"html_url":format!("{RELEASES}/tag/{tag}"),"assets":[
            {"name":"Mercury-macOS.dmg","browser_download_url":url,"digest":digest}]})).unwrap()
    }

    #[test]
    fn prefer_valid_mercury_assets_even_when_legacy_is_first() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let current = "Mercury-macOS.dmg";
        let legacy = "Hermes-macOS.dmg";
        let url = format!("{RELEASES}/download/v0.2.0/{current}");
        let bridge = || {
            let mut build = release("v0.2.0", &digest, &url);
            build.assets.insert(0, Asset {
                name: legacy.into(), digest: Some(digest.clone()),
                browser_download_url: format!("{RELEASES}/download/v0.2.0/{legacy}"),
            });
            build
        };
        let selected = |build| newer(build, "0.1.0", current).unwrap().name;
        // Shipped updaters request exactly the old filename from this same release.
        assert_eq!(newer(bridge(), "0.1.0", legacy).unwrap().name, legacy);
        assert_eq!(selected(bridge()), current);
        let mut invalid_url = bridge();
        invalid_url.assets[1].browser_download_url = "https://example.com".into();
        assert_eq!(selected(invalid_url), legacy);
        let mut missing_digest = bridge();
        missing_digest.assets[1].digest = None;
        assert_eq!(selected(missing_digest), legacy);
        let mut legacy_only = bridge();
        legacy_only.assets.pop();
        assert_eq!(selected(legacy_only), legacy);
        let mut invalid = bridge();
        invalid.assets[0].digest = Some("sha256:invalid".into());
        invalid.assets[1].digest = None;
        assert!(selected(invalid).is_empty());
    }

    #[test]
    fn only_newer_verifiable_releases_are_offered() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let url = format!("{RELEASES}/download/v0.2.0/Mercury-macOS.dmg");
        let found = newer(release("v0.2.0", &digest, &url), "0.1.0", "Mercury-macOS.dmg").unwrap();
        assert_eq!((found.version.as_str(), found.sha256.len()), ("0.2.0", 64));
        assert!(newer(release("v0.1.0", &digest, &url), "0.1.0", "Mercury-macOS.dmg").is_none());
        assert!(newer(release("v0.0.9", &digest, &url), "0.1.0", "Mercury-macOS.dmg").is_none());
        assert!(newer(release("nightly", &digest, &url), "0.1.0", "Mercury-macOS.dmg").is_none());
        // Without a checksum, or from another address, only the release page is offered.
        for (digest, url) in [("", url.as_str()), ("sha256:zz", &url), (&digest, "https://example.com/Mercury-macOS.dmg")] {
            assert!(newer(release("v0.2.0", digest, url), "0.1.0", "Mercury-macOS.dmg").unwrap().url.is_empty());
        }
        for invalid in ["sha256:ab".to_owned(), format!("sha256:{}", "z".repeat(64))] {
            assert!(newer(release("v0.2.0", &invalid, &url), "0.1.0", "Mercury-macOS.dmg").unwrap().url.is_empty());
        }
        let renamed = "https://github.com/itsflownium/renamed-again/releases";
        let mut moved = release("v0.2.0", &digest, &format!("{renamed}/download/v0.2.0/Mercury-macOS.dmg"));
        moved.html_url = format!("{renamed}/tag/v0.2.0");
        assert_eq!(newer(moved, "0.1.0", "Mercury-macOS.dmg").unwrap().name, "Mercury-macOS.dmg");
        for url in [
            format!("{renamed}/download/v0.2.0/Mercury-macOS.dmg"),
            format!("{RELEASES}/download/v0.1.0/Mercury-macOS.dmg"),
            format!("{RELEASES}/download/v0.2.0/Mercury-linux-x86_64.tar.gz"),
            format!("{RELEASES}/download/v0.2.0/Mercury-macOS.dmg?other"),
        ] {
            assert!(newer(release("v0.2.0", &digest, &url), "0.1.0", "Mercury-macOS.dmg").unwrap().url.is_empty());
        }
        for page in [
            "https://github.com/someone/mercury/releases/tag/v1.0.0",
            "https://github.com/itsflownium/x/raw/main/x",
            "https://github.com/itsflownium/../releases/tag/v1.0.0",
            "https://github.com/itsflownium/./releases/tag/v1.0.0",
            "https://github.com/itsflownium//releases/tag/v1.0.0",
            "https://github.com/itsflownium/other%2Fpath/releases/tag/v1.0.0",
            "https://github.com/itsflownium/other/releases/tag/v1.0.1",
        ] {
            assert!(release_root(page, "v1.0.0").is_none(), "{page}");
        }
        assert!(version("0.10.0") > version("0.9.9"));
        assert_eq!(version("1.2"), None);
        assert_eq!(version("v1.2.3+build.5"), Some((1, 2, 3, 0)));
        for bad in ["v1.2.3+../other", "v1.2.3+..\\other", "v1.2.3+file:stream", "v1.2.3+file%2fother"] {
            assert!(version(bad).is_none());
        }
    }

    #[test]
    fn every_merge_to_main_is_an_update_and_the_newest_build_wins() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let at = |tag: &str| release(tag, &digest, &format!("{RELEASES}/download/{tag}/Mercury-macOS.dmg"));
        // Builds of main order by run number, after the release they build on.
        assert!(version("v0.2.0-main.58") > version("v0.2.0-main.57"));
        assert!(version("v0.2.0-main.1") > version("v0.2.0"));
        assert!(version("v0.3.0") > version("v0.2.0-main.900"));
        assert_eq!((version("v0.3.0-rc.1"), version("linux-v0.2.0")), (None, None));
        let releases = || {
            let mut draft = at("v9.0.0"); draft.draft = true;
            vec![at("v0.2.0"), at("v0.2.0-main.58"), at("v0.3.0-rc.1"), draft, at("v0.2.0-main.57"), at("linux-v0.2.0")]
        };
        let pick = newest(releases(), "0.2.0-main.57").unwrap();
        assert_eq!(pick.tag_name, "v0.2.0-main.58");
        let found = newer(pick, "0.2.0-main.57", "Mercury-macOS.dmg").unwrap();
        assert_eq!((found.version.as_str(), found.url.is_empty()), ("0.2.0-main.58", false));
        assert!(newer(at("v0.2.0-main.57"), "0.2.0-main.57", "Mercury-macOS.dmg").is_none(), "the build already installed");
        let release = newest(releases(), "0.2.0").unwrap();
        assert_eq!(release.tag_name, "v0.2.0", "a release install stays on releases");
        assert!(newest(vec![at("v0.2.0-main.58")], "0.2.0").is_none(), "a release install is not offered a main build");
        assert!(newer(at("v0.2.0-main.3"), "0.2.0", "Mercury-macOS.dmg").is_none(), "a release install never takes a main build");
        assert!(newer(at("v0.3.0"), "0.2.0-main.57", "Mercury-macOS.dmg").is_some(), "a main build takes a later release");
    }

    #[test]
    fn stable_tags_must_be_published_and_main_runs_must_be_positive() {
        let at = |tag| release(tag, "", "");
        for bad in ["v1.2.3-main.0", "v1.2.3-main.000"] {
            assert_eq!(version(bad), None);
        }
        for current in ["0.2.0", "0.2.0-main.58"] {
            let mut preview = at("v0.4.0");
            preview.prerelease = true;
            let mut draft = at("v0.5.0");
            draft.draft = true;
            assert!(newer(draft, current, "").is_none());
            assert!(newer(preview, current, "").is_none());
            let mut preview = at("v0.4.0");
            preview.prerelease = true;
            let pick = newest(vec![preview, at("v0.3.0"), at("v0.6.0-main.0")], current).unwrap();
            assert_eq!(pick.tag_name, "v0.3.0");
        }
        let mut mislabeled = at("v0.3.0-main.1");
        mislabeled.prerelease = false;
        assert!(newer(mislabeled, "0.2.0", "").is_none());
        assert!(newer(at("v0.3.0"), "0.2.0", "").is_some());
    }

    #[tokio::test]
    async fn stable_install_finds_the_release_beyond_a_page_of_scheduled_builds() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/releases", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let published = |tag: &str, prerelease| serde_json::json!({
                "tag_name": tag, "html_url": format!("{RELEASES}/tag/{tag}"), "prerelease": prerelease
            });
            let builds: Vec<_> = (1..=30).map(|run| published(&format!("v0.3.0-main.{run}"), true)).collect();
            for (path, body) in [
                ("/latest", published("v0.3.0", false)),
                ("?per_page=30", serde_json::json!(builds)),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&stream).lines();
                assert_eq!(lines.next().unwrap().unwrap(), format!("GET /releases{path} HTTP/1.1"));
                for line in lines {
                    if line.unwrap().is_empty() { break; }
                }
                let body = body.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        assert_eq!(check_for(&api, "0.2.0").await.unwrap().unwrap().version, "0.3.0");
        assert_eq!(check_for(&api, "0.3.0-main.1").await.unwrap().unwrap().version, "0.3.0-main.30");
        server.join().unwrap();
    }

    /// A published file is fetched, checked against its SHA-256 and kept; a file that does not match
    /// is thrown away. A local server stands in for GitHub's download address.
    #[test]
    fn a_downloaded_update_is_kept_only_when_it_matches_its_published_checksum() {
        use std::io::{BufRead, BufReader, Write};
        let body = b"pretend installer bytes".repeat(4096);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let served = body.clone();
        std::thread::spawn(move || for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            let headers: Vec<_> = BufReader::new(&stream).lines().map_while(Result::ok)
                .take_while(|line| !line.is_empty()).collect();
            let agent = concat!("user-agent: Mercury/", env!("CARGO_PKG_VERSION"));
            assert!(headers.iter().any(|line| line.eq_ignore_ascii_case(agent)), "{headers:?}");
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", served.len());
            let _ = stream.write_all(&served);
        });
        let digest: String = ring::digest::digest(&ring::digest::SHA256, &body).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let folder = tempfile::tempdir().unwrap();
        let update = |sha256: String| Update { version: "0.2.0-main.58".into(), page: String::new(), name: "Mercury-macOS.dmg".into(), url: format!("http://{address}/Mercury-macOS.dmg"), sha256 };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        let saved = runtime.block_on(download(update(digest), folder.path().to_owned())).unwrap();
        assert_eq!(saved, folder.path().join("0.2.0-main.58-Mercury-macOS.dmg"));
        assert_eq!(std::fs::read(&saved).unwrap(), body, "the whole file is kept");

        std::fs::remove_file(&saved).unwrap();
        let refused = runtime.block_on(download(update("0".repeat(64)), folder.path().to_owned()));
        assert!(refused.unwrap_err().contains("does not match"));
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0, "nothing is left behind");
    }

    #[test]
    fn about_offers_one_update_action_before_and_after_download() {
        fn nodes(tree: &iced_core::widget::Tree) -> usize {
            1 + tree.children.iter().map(nodes).sum::<usize>()
        }
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let count = |app: &Mercury| nodes(&iced_core::widget::Tree::new(crate::settings::about(app).as_widget()));
            app.updates = State::default();
            let initial = count(&app);
            app.updates.update = Some(offered_update());
            let available = count(&app);
            assert!(available > initial);
            app.updates.saved = Some(PathBuf::from("verified"));
            assert_eq!(count(&app), available);
            let update_click = |app: &Mercury| {
                crate::interaction_tests::click_label(crate::settings::about(app), "Update now")
                    .iter().any(|message| matches!(message, Message::Updates(Action::UpdateNow)))
            };
            assert!(update_click(&app));
            app.updates.busy = true;
            assert!(!update_click(&app));
        });
    }

    #[test]
    fn update_now_chains_download_into_verification_and_guards_active_runs() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let (offered, saved) = downloaded(folder.path(), b"candidate-archive");
            app.updates = State::default();
            let _ = update(&mut app, Action::Checked(true, Ok(Some(offered.clone()))));

            // Active turn blocks UpdateNow before starting download or install.
            app.running = true;
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::UpdateNow)).is_none());
            assert!(!app.updates.busy && !app.updates.auto_install);
            assert!(app.updates.note.as_deref().unwrap().contains("Wait for the current response"));
            app.running = false;

            // UpdateNow starts download and arms auto_install.
            let download_task = update(&mut app, Action::UpdateNow);
            assert!(iced_runtime::task::into_stream(download_task).is_some());
            assert!(app.updates.busy && app.updates.auto_install);

            for action in [Action::Download, Action::UpdateNow] {
                assert!(iced_runtime::task::into_stream(update(&mut app, action)).is_none());
                assert!(app.updates.auto_install, "repeated actions leave the original download armed");
            }

            // Completing the download automatically chains into verification/install.
            let verify_task = update(&mut app, Action::Downloaded(offered.clone(), Ok(saved.clone())));
            assert!(iced_runtime::task::into_stream(verify_task).is_some());
            assert!(app.updates.busy && !app.updates.auto_install);
            assert_eq!(app.updates.saved.as_ref(), Some(&saved));

            // If already downloaded, UpdateNow goes straight to verification/install.
            app.updates.busy = false;
            let direct_install = update(&mut app, Action::UpdateNow);
            assert!(iced_runtime::task::into_stream(direct_install).is_some());
            assert!(app.updates.busy && !app.updates.auto_install);
        });
    }

    #[test]
    fn either_the_license_directory_or_native_host_marks_a_dedicated_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Mercury");
        let exe = root.join("bin/mercury");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(&exe, b"fixture").unwrap();
        let expected = root.canonicalize().unwrap();
        let host = root.join("bin/mercury-python-host");
        std::fs::write(&host, b"fixture").unwrap();
        assert_eq!(linux_install_root(&exe), Some(expected.clone()));
        std::fs::remove_file(host).unwrap();
        assert_eq!(linux_install_root(&exe), None);
        std::fs::create_dir_all(root.join("share/licenses/mercury")).unwrap();
        assert_eq!(linux_install_root(&exe), Some(expected));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_install_root_refuses_shared_prefixes_and_non_bundle_dirs() {
        use std::os::unix::fs::PermissionsExt;

        for path in ["/", "/usr", "/usr/local", "/opt"] {
            assert!(is_shared_linux_prefix(std::path::Path::new(path)));
        }
        let base = directories::BaseDirs::new().unwrap();
        assert!(is_shared_linux_prefix(&base.home_dir().canonicalize().unwrap()));
        if let Some(local) = base.data_local_dir().parent().and_then(|dir| dir.canonicalize().ok()) {
            assert!(is_shared_linux_prefix(&local));
        }

        let temp = tempfile::tempdir().unwrap();

        // 1. Plain ~/.local-like layout (bin/mercury + unrelated bin + share/state): MUST be refused.
        let fake_local = temp.path().join("dot-local");
        std::fs::create_dir_all(fake_local.join("bin")).unwrap();
        std::fs::create_dir_all(fake_local.join("share")).unwrap();
        std::fs::create_dir_all(fake_local.join("state")).unwrap();
        let plain_exe = fake_local.join("bin/mercury");
        std::fs::write(&plain_exe, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&plain_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(linux_install_root(&plain_exe).is_none(), "shared prefix with state/ must be refused");

        // 2. Folder with only bin/mercury and no Mercury bundle marker: MUST be refused.
        let bare = temp.path().join("bare");
        std::fs::create_dir_all(bare.join("bin")).unwrap();
        let bare_exe = bare.join("bin/mercury");
        std::fs::write(&bare_exe, "#!/bin/sh\necho ok\n").unwrap();
        assert!(linux_install_root(&bare_exe).is_none(), "missing bundle marker must be refused");

        // 3. Dedicated bundle with an unrelated binary in bin/: MUST be refused.
        let shared_bin = temp.path().join("shared-bin");
        std::fs::create_dir_all(shared_bin.join("bin")).unwrap();
        std::fs::create_dir_all(shared_bin.join("share/applications")).unwrap();
        let shared_exe = shared_bin.join("bin/mercury");
        std::fs::write(&shared_exe, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(shared_bin.join("bin/other-app"), "#!/bin/sh\n").unwrap();
        std::fs::write(shared_bin.join("share/applications/io.github.itsflownium.mercury.desktop"), "[Desktop Entry]\n").unwrap();
        assert!(linux_install_root(&shared_exe).is_none(), "bin/ with unrelated binaries must be refused");

        // 4. Dedicated per-user Mercury bundle (both direct and via symlink): accepted.
        let bundle = temp.path().join("opt/mercury");
        std::fs::create_dir_all(bundle.join("bin")).unwrap();
        std::fs::create_dir_all(bundle.join("share/applications")).unwrap();
        let bundle_exe = bundle.join("bin/mercury");
        std::fs::write(&bundle_exe, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(bundle.join("share/applications/io.github.itsflownium.mercury.desktop"), "[Desktop Entry]\n").unwrap();
        let symlink = fake_local.join("bin/mercury-link");
        std::os::unix::fs::symlink(&bundle_exe, &symlink).unwrap();
        let expected = std::fs::canonicalize(&bundle).unwrap();
        assert_eq!(linux_install_root(&bundle_exe), Some(expected.clone()));
        assert_eq!(linux_install_root(&symlink), Some(expected));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_archive_exchanges_atomically_preserves_prior_and_reads_verified_bytes() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let opt_dir = temp.path().join("opt");
        let install_root = opt_dir.join("mercury");
        std::fs::create_dir_all(install_root.join("bin")).unwrap();
        std::fs::create_dir_all(install_root.join("share/applications")).unwrap();
        let exe = install_root.join("bin/mercury");
        std::fs::write(&exe, "#!/bin/sh\necho 'Mercury 0.4.0'\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(install_root.join("share/applications/io.github.itsflownium.mercury.desktop"), "[Desktop Entry]\n").unwrap();

        let bundle = |script: Option<&str>, desktop: bool, link_bin: bool| -> Vec<u8> {
            let src = tempfile::tempdir().unwrap();
            let root = src.path().join("Mercury");
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::create_dir_all(root.join("share/applications")).unwrap();
            if desktop {
                std::fs::write(root.join("share/applications/io.github.itsflownium.mercury.desktop"), "[Desktop Entry]\n").unwrap();
            }
            if let Some(body) = script {
                let target = root.join("bin/mercury");
                std::fs::write(&target, body).unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
            } else {
                std::fs::create_dir(root.join("bin/mercury")).unwrap();
            }
            if link_bin {
                std::fs::rename(root.join("bin"), root.join("other")).unwrap();
                std::os::unix::fs::symlink("other", root.join("bin")).unwrap();
            }
            let archive = src.path().join("bundle.tar.gz");
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(src.path())
                .arg("Mercury")
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::read(&archive).unwrap()
        };

        let make_tar_bytes = |script: Option<&str>| bundle(script, true, false);
        // Verify bytes via VerifiedInstaller, then unlink the path on disk before applying:
        // extraction must use the original hashed bytes even after an in-place rewrite.
        let good_v5 = make_tar_bytes(Some("#!/bin/sh\necho 'Mercury 0.5.0'\n"));
        let dl_dir = tempfile::tempdir().unwrap();
        let (selected, archive_path) = downloaded(dl_dir.path(), &good_v5);
        let verified = VerifiedInstaller::read(&archive_path, &selected, MAX_DOWNLOAD).unwrap();
        std::fs::write(&archive_path, b"changed in place after verification").unwrap();
        std::fs::remove_file(&archive_path).unwrap();

        let (installed, prior_v4) = apply_linux_archive(&verified.archive, &install_root).unwrap();
        let out = Command::new(&installed).arg("--version").output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Mercury 0.5.0");

        // Prior 0.4.0 install is preserved intact beside install_root.
        let prior_out = Command::new(prior_v4.join("bin/mercury")).arg("--version").output().unwrap();
        assert!(prior_out.status.success());
        assert_eq!(String::from_utf8_lossy(&prior_out.stdout).trim(), "Mercury 0.4.0");

        // A second update preserves 0.5.0 in a distinct directory without deleting prior_v4.
        let good_v6 = make_tar_bytes(Some("#!/bin/sh\necho 'Mercury 0.6.0'\n"));
        let (selected2, archive_path2) = downloaded(dl_dir.path(), &good_v6);
        let verified2 = VerifiedInstaller::read(&archive_path2, &selected2, MAX_DOWNLOAD).unwrap();
        let (installed2, prior_v5) = apply_linux_archive(&verified2.archive, &install_root).unwrap();
        assert_ne!(prior_v4, prior_v5);
        assert!(prior_v4.join("bin/mercury").is_file(), "earlier backup must remain preserved");
        assert_eq!(
            String::from_utf8_lossy(&Command::new(prior_v5.join("bin/mercury")).arg("--version").output().unwrap().stdout).trim(),
            "Mercury 0.5.0"
        );
        assert_eq!(
            String::from_utf8_lossy(&Command::new(&installed2).arg("--version").output().unwrap().stdout).trim(),
            "Mercury 0.6.0"
        );

        // A writable parent alone is not enough. Never swap a missing installation.
        assert!(!try_linux_update(&verified.archive, &opt_dir.join("missing"), u32::MAX).unwrap());
        for (desktop, link_bin) in [(false, false), (true, true)] {
            let malformed = bundle(Some("#!/bin/sh\nexit 0\n"), desktop, link_bin);
            let (sel, p) = downloaded(dl_dir.path(), &malformed);
            let incomplete = VerifiedInstaller::read(&p, &sel, MAX_DOWNLOAD).unwrap();
            let error = try_linux_update(&incomplete.archive, &install_root, u32::MAX).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        }

        let (sel, p) = downloaded(dl_dir.path(), &make_tar_bytes(None));
        let invalid = VerifiedInstaller::read(&p, &sel, MAX_DOWNLOAD).unwrap();
        assert_eq!(apply_linux_archive(&invalid.archive, &install_root).unwrap_err().kind(), std::io::ErrorKind::InvalidData);

        // A failing --version must also leave the current install untouched.
        {
            let broken = make_tar_bytes(Some("#!/bin/sh\nexit 1\n"));
            let (sel, p) = downloaded(dl_dir.path(), &broken);
            let ver = VerifiedInstaller::read(&p, &sel, MAX_DOWNLOAD).unwrap();
            assert!(apply_linux_archive(&ver.archive, &install_root).is_err());
        }
        assert_eq!(
            String::from_utf8_lossy(&Command::new(&installed2).arg("--version").output().unwrap().stdout).trim(),
            "Mercury 0.6.0"
        );

        // The relaunch uses a fixture binary and a PID outside Linux's process range.
        let relaunch = make_tar_bytes(Some("#!/bin/sh\nif [ $# -eq 0 ]; then touch \"$0.started\"; fi\n"));
        let (sel, p) = downloaded(dl_dir.path(), &relaunch);
        let ready = VerifiedInstaller::read(&p, &sel, MAX_DOWNLOAD).unwrap();
        assert!(try_linux_update(&ready.archive, &install_root, i32::MAX as u32).unwrap());
        let started = install_root.join("bin/mercury.started");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "updated fixture did not relaunch");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
