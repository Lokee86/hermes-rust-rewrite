//! Bot Desktop (bots/desktop/runtime.py): one headless Xfce desktop per bot, served by Xvnc over
//! RFB on a private Unix socket, watched and driven from Mercury's Screen card and pane.
//!
//! - `lease`: who drives the screen, the agent or one human viewer (Take over / Hand back).
//! - `rfb`: the VNC client the thumbnail and the live view read the screen through.
//!
//! Layout under `<agent>/bot-desktop/`: `display` (the X display number this agent keeps),
//! `rfb.sock`, `Xauthority`, `env` (DISPLAY/XAUTHORITY/DBUS published by the launcher once Xfce's
//! bus exists), `launcher.pid` (pid and its start time, so a reused pid is never taken for it),
//! `launcher.log`, `xdg/` (its own XDG config, so two agents never share xfconf), `lease.json`.
//! The launcher adapts upstream's `launcher.sh` for Mercury and reuses existing Xfce panel bindings.
//!
//! Like upstream, the screen runs on Linux hosts; elsewhere the status says so. Adjustments: a
//! screen inside a Docker/SSH sandbox and the idle self-stop are not run by this build, and a
//! missing package is installed by the person with the command shown, not through a sudo prompt.
pub mod lease;
pub mod rfb;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::{collections::BTreeMap, path::{Path, PathBuf}, time::{Duration, Instant}};

/// The programs the launcher runs.
pub const REQUIRED_BINARIES: [&str; 10] = ["Xvnc", "xfwm4", "xfce4-panel", "xfdesktop", "xfsettingsd", "dbus-run-session", "xauth", "xdpyinfo", "setxkbmap", "xprop"];
const LAUNCHER: &str = include_str!("../assets/bot-desktop/launcher.sh");
const WALLPAPER: &[u8] = include_bytes!("../assets/bot-desktop/wallpaper.png");
pub const GEOMETRY: &str = "1440x900";
/// A private band of X display numbers; below 10 collide with real seats.
const DISPLAYS: std::ops::RangeInclusive<u32> = 20..=89;
/// The thumbnail's largest size and JPEG quality (thumbnail.py).
pub const THUMB_MAX: (u32, u32) = (960, 600);

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Status {
    pub profile: String,
    pub supported: bool,
    pub installed: bool,
    pub missing: Vec<String>,
    pub running: bool,
    pub pid: Option<u32>,
    pub display: Option<String>,
    pub socket: Option<String>,
    pub geometry: String,
    pub install_command: Option<String>,
}

pub fn supported_host() -> bool { cfg!(target_os = "linux") }

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

pub fn missing_binaries() -> Vec<String> {
    REQUIRED_BINARIES.iter().filter(|program| !on_path(program)).map(|p| (*p).to_owned()).collect()
}

/// The package install for this distro family (runtime.py PACKAGES).
pub fn install_command() -> Option<String> {
    let (manager, packages): (&str, &[&str]) = if on_path("apt-get") {
        ("apt-get install -y", &["tigervnc-standalone-server", "xfce4-panel", "xfwm4", "xfdesktop4", "xfce4-settings", "xfce4-terminal", "dbus-x11", "x11-xserver-utils", "x11-utils", "x11-xkb-utils", "xauth", "fonts-dejavu-core"])
    } else if on_path("dnf") {
        ("dnf install -y", &["tigervnc-x11-server", "xfce4-panel", "xfwm4", "xfdesktop", "xfce4-settings", "xfce4-terminal", "dbus-daemon", "xsetroot", "xset", "xdpyinfo", "xprop", "xorg-x11-xauth", "setxkbmap", "dejavu-sans-fonts"])
    } else if on_path("pacman") {
        ("pacman -S --needed --noconfirm", &["tigervnc", "xfce4-panel", "xfwm4", "xfdesktop", "xfce4-settings", "xfce4-terminal", "dbus", "xorg-xsetroot", "xorg-xset", "xorg-xdpyinfo", "xorg-xprop", "xorg-xauth", "xorg-setxkbmap", "ttf-dejavu"])
    } else {
        return None;
    };
    Some(format!("sudo {manager} {}", packages.join(" ")))
}

/// Holds `path` locked across processes until the returned file is dropped. Opened for reading
/// and writing: Windows refuses to lock a handle opened only to append.
fn lock_file(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::options().read(true).write(true).create(true).truncate(false).open(path)?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// The process's start time in clock ticks since boot (field 22 of /proc/<pid>/stat), which a
/// reused pid does not share. A process that has exited but not been reaped (state Z) is gone.
fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if fields.next()? == "Z" || fields.nth(1)?.parse::<u32>().ok()? != pid { return None; }
    fields.nth(16)?.parse().ok()
}

/// One agent's screen.
pub struct Desktop { home: PathBuf, profile: String }

impl Desktop {
    pub fn new(home: impl Into<PathBuf>, profile: impl Into<String>) -> Self { Self { home: home.into(), profile: profile.into() } }
    pub fn home(&self) -> &Path { &self.home }
    pub fn dir(&self) -> PathBuf { self.home.join("bot-desktop") }
    fn socket_path(&self) -> PathBuf { self.dir().join("rfb.sock") }

    /// The launcher's pid while that same process still runs.
    pub fn launcher_pid(&self) -> Option<u32> {
        let text = std::fs::read_to_string(self.dir().join("launcher.pid")).ok()?;
        let mut parts = text.split_whitespace();
        let (pid, born): (u32, u64) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        (started(pid) == Some(born)).then_some(pid)
    }

    /// DISPLAY and the rest, as the launcher published them.
    pub fn published_env(&self) -> BTreeMap<String, String> {
        std::fs::read_to_string(self.dir().join("env")).unwrap_or_default().lines()
            .filter_map(|line| line.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
    }

    pub fn running(&self) -> bool { self.launcher_pid().is_some() && self.published_env().contains_key("DISPLAY") && self.socket_path().exists() }

    pub fn status(&self) -> Status {
        let supported = supported_host();
        let missing = if supported { missing_binaries() } else { REQUIRED_BINARIES.iter().map(|p| (*p).to_owned()).collect() };
        let running = supported && self.running();
        Status {
            profile: self.profile.clone(), supported, installed: missing.is_empty(),
            install_command: (supported && !missing.is_empty()).then(install_command).flatten(),
            missing, running, pid: running.then(|| self.launcher_pid()).flatten(),
            display: running.then(|| self.published_env().get("DISPLAY").cloned()).flatten(),
            socket: running.then(|| self.socket_path().display().to_string()),
            geometry: GEOMETRY.into(),
        }
    }

    fn pick_display(&self) -> Result<u32> {
        let kept = std::fs::read_to_string(self.dir().join("display")).ok().and_then(|n| n.trim().parse().ok()).filter(|n| DISPLAYS.contains(n));
        let free = |n: u32| !Path::new(&format!("/tmp/.X{n}-lock")).exists() && !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists();
        let number = kept.filter(|n| free(*n)).or_else(|| DISPLAYS.clone().find(|n| free(*n))).context("no free X display number between 20 and 89")?;
        std::fs::write(self.dir().join("display"), number.to_string())?;
        Ok(number)
    }

    fn clear_runtime_files(&self) {
        let dir = self.dir();
        for name in ["launcher.pid", "env", "rfb.sock"] {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }

    /// Starts this agent's desktop (idempotent) and waits for it to publish its display.
    pub fn start(&self, wait: Duration) -> Result<Status> {
        if !supported_host() { bail!("Bot screens run on Linux hosts"); }
        let missing = missing_binaries();
        if !missing.is_empty() {
            let how = install_command().map_or_else(|| "Install TigerVNC (Xvnc) and the Xfce core with this distro's tools.".to_owned(), |c| format!("Run on the host: {c}"));
            bail!("This screen needs {} on the host. {how}", missing.join(", "));
        }
        let dir = self.dir();
        private_dir(&dir)?;
        let _start_lock = lock_file(&dir.join("start.lock"))?;
        if self.running() { return Ok(self.status()); }
        // The host-wide band of display numbers is shared by every agent: pick under one lock.
        let mut allocation = Some(lock_file(&std::env::temp_dir().join("mercury-bot-desktop-display.lock"))?);
        let number = self.pick_display()?;
        self.clear_runtime_files();
        lease::release(&self.home, "", true)?;
        std::fs::write(dir.join("launcher.sh"), LAUNCHER)?;
        std::fs::write(dir.join("wallpaper.png"), WALLPAPER)?;
        let log = std::fs::File::create(dir.join("launcher.log"))?;
        let mut command = std::process::Command::new("bash");
        command.arg(dir.join("launcher.sh")).current_dir(&dir).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log)
            .env("MERCURY_BD_PROFILE", &self.profile).env("MERCURY_BD_DISPLAY_NUM", number.to_string())
            .env("MERCURY_BD_SOCKET", self.socket_path()).env("MERCURY_BD_XAUTH", dir.join("Xauthority"))
            .env("MERCURY_BD_ENV_FILE", dir.join("env")).env("MERCURY_BD_CONFIG_HOME", dir.join("xdg"))
            .env("MERCURY_BD_GEOMETRY", GEOMETRY).env("MERCURY_BD_WALLPAPER", dir.join("wallpaper.png"));
        // Its own process group, so stop() ends exactly this launch (Xvnc, the bus, Xfce).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().context("could not run the screen's launcher")?;
        let pid = child.id();
        let recorded = started(pid).context("could not identify the screen launcher").and_then(|started| {
            std::fs::write(dir.join("launcher.pid"), format!("{pid} {started}")).context("could not record the screen launcher")
        });
        if let Err(error) = recorded {
            terminate_child(&mut child);
            self.clear_runtime_files();
            return Err(error);
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if allocation.is_some() && Path::new(&format!("/tmp/.X{number}-lock")).exists() {
                drop(allocation.take());
            }
            match child.try_wait() {
                Ok(Some(code)) => {
                    self.clear_runtime_files();
                    let log = std::fs::read(dir.join("launcher.log")).unwrap_or_default();
                    let tail = String::from_utf8_lossy(&log[log.len().saturating_sub(2000)..]).into_owned();
                    bail!("The screen's launcher exited with {code}:\n{tail}");
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_child(&mut child);
                    self.clear_runtime_files();
                    return Err(error).context("could not wait for the screen launcher");
                }
            }
            if dir.join("env").exists() && self.socket_path().exists() {
                // Reaped whenever it ends, by stop() or on its own, so it never lingers as a zombie.
                std::thread::spawn(move || child.wait());
                return Ok(self.status());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Giving up takes the launch down, or it would come up later as a screen whose start failed.
        terminate_child(&mut child);
        self.clear_runtime_files();
        bail!("The screen did not start within {}s (see {})", wait.as_secs(), dir.join("launcher.log").display())
    }

    /// Stops this agent's desktop: its whole process group, then the published files.
    pub fn stop(&self) -> Result<Status> {
        let dir = self.dir();
        if !dir.is_dir() { return Ok(self.status()); }
        let _start_lock = lock_file(&dir.join("start.lock"))?;
        self.stop_locked();
        lease::release(&self.home, "", true)?;
        Ok(self.status())
    }

    /// Ends the launcher's process group and clears the published files. The caller holds the
    /// screen's start lock; the lease is left to the caller.
    fn stop_locked(&self) {
        let dir = self.dir();
        if !dir.is_dir() { return; }
        if let Some(pid) = self.launcher_pid() {
            signal_group(pid, "TERM");
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.launcher_pid() == Some(pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if self.launcher_pid() == Some(pid) { signal_group(pid, "KILL"); }
        }
        self.clear_runtime_files();
    }

    /// Sends one input exchange to the running screen only while the agent still holds the
    /// lease at `epoch`: connects and handshakes first, then the lease lock validates the epoch
    /// and the pointer or key messages are written under it. A takeover claimed during the
    /// handshake (even one handed back since) leaves the exchange stale and unsent; returns
    /// whether it was written.
    #[cfg(unix)]
    pub fn send_input_observed(&self, epoch: u64, bytes: &[u8]) -> Result<bool> {
        let mut stream = self.connect()?;
        rfb::handshake(&mut stream)?;
        lease::while_agent_epoch(&self.home, epoch, || {
            use std::io::Write;
            stream.write_all(bytes)?;
            Ok(())
        })
    }

    /// Bot screens run on Linux hosts only, so there is nothing to send input to here.
    #[cfg(not(unix))]
    #[cfg_attr(test, mutants::skip)]
    pub fn send_input_observed(&self, _epoch: u64, _bytes: &[u8]) -> Result<bool> { bail!("Bot screens run on Linux hosts") }

    /// One JPEG of the screen when it is running and the agent holds it (see [`Self::thumbnail`]),
    /// or `None` here: bot screens run on Linux hosts.
    #[cfg(unix)]
    pub fn screenshot(&self) -> Result<Option<Vec<u8>>> { self.thumbnail() }

    /// Bot screens run on Linux hosts only, so there is no screen to picture here.
    #[cfg(not(unix))]
    #[cfg_attr(test, mutants::skip)]
    pub fn screenshot(&self) -> Result<Option<Vec<u8>>> { Ok(None) }

    /// Connects to the running screen.
    #[cfg(unix)]
    pub fn connect(&self) -> Result<std::os::unix::net::UnixStream> {
        if !self.running() { bail!("the screen is not running"); }
        let stream = std::os::unix::net::UnixStream::connect(self.socket_path()).context("could not reach the screen")?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok(stream)
    }

    /// One JPEG of the screen, scaled to fit `THUMB_MAX`, or `None` while it is off or a human
    /// holds control (the frame may show what they type). A frame grabbed while control moved is
    /// dropped too: it may already be the human's session.
    #[cfg(unix)]
    pub fn thumbnail(&self) -> Result<Option<Vec<u8>>> {
        let before = lease::get(&self.home);
        if before.human() || !self.running() { return Ok(None); }
        let frame = rfb::grab(&mut self.connect()?)?;
        let thumbnail = jpeg(&frame, THUMB_MAX)?;
        let after = lease::get(&self.home);
        Ok((!after.human() && after.epoch == before.epoch).then_some(thumbnail))
    }
}

/// Scales a frame to fit `max` and encodes it as JPEG.
pub fn jpeg(frame: &rfb::Frame, max: (u32, u32)) -> Result<Vec<u8>> {
    let image = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone()).context("frame size mismatch")?;
    let image = image::DynamicImage::ImageRgba8(image).thumbnail(max.0, max.1).to_rgb8();
    let mut out = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 72).encode_image(&image)?;
    Ok(out.into_inner())
}

/// Retires this agent's desktop only while the agent still holds the screen lease at `epoch`:
/// the screen's start lock is held, then the lease lock validates the epoch and hands control
/// back to the agent at a new epoch, and the launcher's process group stops under both locks.
/// A takeover claimed before this call makes the retirement stale: nothing stops, the lease
/// stays with its holder, and this returns false.
pub fn retire_screen(home: &Path, epoch: u64) -> Result<bool> {
    let desktop = Desktop::new(home, "");
    let dir = desktop.dir();
    if !dir.is_dir() { return Ok(true); }
    let _start_lock = lock_file(&dir.join("start.lock"))?;
    lease::retire_observed(home, epoch, || {
        desktop.stop_locked();
        Ok(())
    })
}

fn terminate_child(child: &mut std::process::Child) {
    let pid = child.id();
    signal_group(pid, "TERM");
    let deadline = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if !matches!(child.try_wait(), Ok(Some(_))) {
        signal_group(pid, "KILL");
        let _ = child.kill();
    }
    let _ = child.wait();
}

fn signal_group(pid: u32, signal: &str) {
    let _ = std::process::Command::new("kill").arg(format!("-{signal}")).arg("--").arg(format!("-{pid}"))
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
}

#[cfg(test)]
mod tests;
