//! The sandboxed browser behind the optional `browser` tool: one headless Chromium-family
//! process per (profile, session) with its own user-data directory, driven over the DevTools
//! protocol.
//!
//! The sandbox never touches the host desktop: it is a separate process with its own profile
//! directory under the profile's `browser-sandbox/` folder, and when no browser executable can be
//! started the target is simply unavailable and the operation is refused.
//!
//! This module owns transport, not policy: it imports nothing from the engine. The caller
//! validates the page's origin, hands in the fill script the vault broker built, and masks every
//! returned title and file name with the forms the vault broker named.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// One DevTools protocol command and its reply. The socket and the test fixture both implement it.
pub trait Exchange: Send {
    fn send(&mut self, method: &str, params: Value) -> Result<Value>;
}

/// The DevTools protocol over the page target's WebSocket.
pub struct Cdp {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl Cdp {
    pub fn connect(url: &str) -> Result<Self> {
        let (socket, _reply) = tungstenite::connect(url)
            .with_context(|| format!("could not connect to the sandboxed browser at {url}"))?;
        Ok(Self { socket, next_id: 0 })
    }
}

impl Exchange for Cdp {
    fn send(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"id": id, "method": method, "params": params});
        self.socket.send(tungstenite::Message::Text(request.to_string().into()))?;
        loop {
            match self.socket.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let reply: Value = serde_json::from_str(text.as_str())
                        .context("the browser sent an unreadable reply")?;
                    if reply.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if let Some(error) = reply.get("error") {
                        let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                        bail!("the browser refused {method}: {message}");
                    }
                    return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
                }
                Ok(tungstenite::Message::Ping(payload)) => {
                    self.socket.send(tungstenite::Message::Pong(payload))?;
                }
                Ok(tungstenite::Message::Close(_)) | Err(_) => {
                    bail!("The sandboxed browser closed its connection");
                }
                Ok(_) => {}
            }
        }
    }
}

/// What a navigation tells the model: where the page landed and its title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInfo {
    pub origin: String,
    pub title: String,
}

/// One sandboxed browser session.
pub struct Session {
    exchange: Box<dyn Exchange>,
    process: Option<Child>,
    downloads: PathBuf,
    origin: String,
    /// The masked forms of a vault fill that is live on the current document, if any.
    masks: Option<Vec<String>>,
}

impl Session {
    /// A session over a supplied exchange (the test fixture), with downloads under `root`.
    pub fn over(exchange: Box<dyn Exchange>, root: &Path) -> Self {
        Self {
            exchange,
            process: None,
            downloads: root.join("downloads"),
            origin: String::new(),
            masks: None,
        }
    }

    /// The origin of the page currently open, empty before the first navigation.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Whether a vault fill is live on the current document.
    pub fn filled(&self) -> bool {
        self.masks.is_some()
    }

    fn evaluate(&mut self, expression: &str) -> Result<Value> {
        let reply = self.exchange.send("Runtime.evaluate", json!({"expression": expression, "returnByValue": true}))?;
        if reply.get("exceptionDetails").is_some() {
            bail!("The page script failed");
        }
        Ok(reply.get("result").and_then(|result| result.get("value")).cloned().unwrap_or(Value::Null))
    }

    /// Open `url` at the already-validated `origin` and read the page's title. Returns the raw
    /// title and the masked forms of a fill that was live before this navigation, which the
    /// caller uses to mask the title. A refused navigation leaves the live fill in place,
    /// because the old document is still on screen.
    pub fn navigate(&mut self, url: &str, origin: &str) -> Result<(PageInfo, Vec<String>)> {
        self.exchange.send("Page.navigate", json!({"url": url}))?;
        let title = self.evaluate("document.title")?;
        let title = title.as_str().unwrap_or_default().to_owned();
        let masks = self.masks.take().unwrap_or_default();
        self.origin = origin.to_owned();
        Ok((PageInfo { origin: origin.to_owned(), title }, masks))
    }

    /// Capture the page as base64 PNG. Refused while a filled login is on the page: an image
    /// attachment cannot be redacted, so it must never carry a filled secret.
    pub fn screenshot(&mut self) -> Result<String> {
        ensure!(!self.filled(), "A filled login is on the page; navigate before a screenshot");
        let reply = self.exchange.send("Page.captureScreenshot", json!({"format": "png"}))?;
        let data = reply.get("data").and_then(Value::as_str).context("The browser returned no screenshot")?;
        Ok(data.to_owned())
    }

    /// Run the fill script the vault broker built and report how many fields the page holds. The
    /// page is marked as carrying a live fill as soon as the script runs, so a refusal can never
    /// leave a value on screen that a later screenshot or title could reveal.
    pub fn fill_login(&mut self, script: &str, fields: usize, masks: Vec<String>) -> Result<usize> {
        self.masks = Some(masks);
        let reply = self.evaluate(script)?;
        let held = |field: &str| reply.get(field).and_then(Value::as_bool).unwrap_or(false);
        ensure!(held("password"), "The page has no password field that kept the fill");
        ensure!(held("identifier"), "The page has no identifier field that kept the fill");
        ensure!(fields < 3 || held("otp"), "The page did not keep the one-time code");
        Ok(fields)
    }

    /// Download `url` into the session's download folder and report the file name, its size and
    /// the masked forms of a live fill the caller must mask the name with. A failed download
    /// keeps that live fill in place.
    pub fn download(&mut self, url: &str, timeout: Duration) -> Result<(String, u64, Vec<String>)> {
        std::fs::create_dir_all(&self.downloads)?;
        let before = files_in(&self.downloads)?;
        let outcome = (|| -> Result<(String, u64)> {
            self.exchange.send("Page.setDownloadBehavior", json!({"behavior": "allow", "downloadPath": self.downloads}))?;
            self.exchange.send("Page.navigate", json!({"url": url}))?;
            wait_download(&self.downloads, &before, timeout)
        })();
        match outcome {
            Ok((name, bytes)) => Ok((name, bytes, self.masks.take().unwrap_or_default())),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The JavaScript one fill runs in the page. Values travel JSON-quoted, and each field is written
/// through the native value setter and given the input and change events a framework listens
/// for; the script then reads each field back so a page that reverted a value is a refusal.
pub fn fill_script(identifier: &str, secret: &str, otp: Option<&str>) -> String {
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned());
    let code = match otp {
        Some(otp) => format!("set(otp, {})", quoted(otp)),
        None => "true".to_owned(),
    };
    format!(
        "(() => {{\n  const set = (el, value) => {{\n    if (!el) return false;\n    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;\n    setter.call(el, value);\n    el.dispatchEvent(new Event('input', {{bubbles: true}}));\n    el.dispatchEvent(new Event('change', {{bubbles: true}}));\n    return el.value === value;\n  }};\n  const password = document.querySelector('input[type=password]');\n  const identifier = document.querySelector('input[type=email], input[type=text], input[name=username], input[name=login]');\n  const otp = document.querySelector('input[autocomplete=one-time-code], input[name=otp], input[name=code], input[type=tel]');\n  return {{\n    password: set(password, {0}),\n    identifier: set(identifier, {1}),\n    otp: {2}\n  }};\n}})()",
        quoted(secret),
        quoted(identifier),
        code,
    )
}
/// The files a download folder holds now, ignoring a partial `.crdownload` file.
pub fn files_in(dir: &Path) -> Result<Vec<String>> {
    let entries = std::fs::read_dir(dir)?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.ends_with(".crdownload"))
        .collect();
    names.sort();
    Ok(names)
}

/// Wait for a download that was not in `dir` when `before` was taken. A partially written
/// `.crdownload` file is not a finished download, and a file that was there before is untouched.
pub fn wait_download(dir: &Path, before: &[String], timeout: Duration) -> Result<(String, u64)> {
    let start = Instant::now();
    loop {
        let now = files_in(dir)?;
        if let Some(name) = now.iter().find(|name| !before.contains(name)) {
            let bytes = std::fs::metadata(dir.join(name))?.len();
            return Ok((name.clone(), bytes));
        }
        if start.elapsed() >= timeout {
            bail!("The sandboxed browser did not finish a download");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn browser_settings(profile: &Path) -> Option<serde_yaml::Value> {
    let bytes = std::fs::read(profile.join("config.yaml")).ok()?;
    let settings: serde_yaml::Value = serde_yaml::from_slice(&bytes).ok()?;
    settings.get("browser").cloned()
}

/// One string setting from the profile's `browser` block in `config.yaml`.
pub fn setting(profile: &Path, key: &str) -> Option<String> {
    browser_settings(profile)?.get(key)?.as_str().map(str::to_owned)
}

/// Whether this profile allows unattended access: a standing permission for the session instead
/// of a decision for every call. Defaults to false.
pub fn unattended(profile: &Path) -> bool {
    browser_settings(profile)
        .and_then(|browser| browser.get("unattended").and_then(serde_yaml::Value::as_bool))
        .unwrap_or(false)
}

/// The candidates a Chromium-family browser installs at on each platform.
const INSTALLED: [&str; 10] = [
    "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
    "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
    "C:/Program Files/Google/Chrome/Application/chrome.exe",
    "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/google-chrome",
];

pub fn find_installed(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|path| path.is_file())
}

pub fn find_on_path(paths: &std::ffi::OsStr, windows: bool) -> Option<PathBuf> {
    let names = ["chromium", "chromium-browser", "google-chrome", "google-chrome-stable", "msedge"];
    std::env::split_paths(paths)
        .flat_map(|dir| {
            names.iter().map(move |name| {
                if windows { dir.join(format!("{name}.exe")) } else { dir.join(name) }
            })
        })
        .find(|path| path.is_file())
}

/// Pick the browser to start: a named executable must be a file (a missing one makes the target
/// unavailable instead of choosing another browser), otherwise an installed one is looked for.
pub fn resolve(named: Option<String>, installed: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    match named {
        Some(named) => {
            let path = PathBuf::from(named);
            path.is_file().then_some(path)
        }
        None => installed(),
    }
}

/// The browser for this profile's sandbox target: `browser.executable` from the profile's
/// `config.yaml`, else `MERCURY_BROWSER`, else an installed Chromium-family browser.
pub fn executable(profile: &Path) -> Option<PathBuf> {
    let configured = setting(profile, "executable")
        .or_else(|| std::env::var_os("MERCURY_BROWSER").map(|value| value.to_string_lossy().into_owned()));
    resolve(configured, || {
        find_installed(&INSTALLED).or_else(|| std::env::var_os("PATH").and_then(|paths| find_on_path(&paths, cfg!(windows))))
    })
}

/// Wait for the browser to publish its debugging port in `DevToolsActivePort`, failing fast when
/// the process exited and on the wait deadline.
pub fn wait_devtools_port(path: &Path, wait: Duration, mut exited: impl FnMut() -> bool) -> Result<u16> {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(port) = text.lines().next().and_then(|line| line.trim().parse::<u16>().ok())
        {
            return Ok(port);
        }
        if exited() {
            bail!("The sandboxed browser exited before it was ready");
        }
        if start.elapsed() >= wait {
            bail!("The sandboxed browser did not become ready");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether `reply` is a complete HTTP reply: its header block ended and, when the head names a
/// Content-Length, that many body bytes arrived. A reply without a length ends at EOF.
pub fn reply_complete(reply: &[u8]) -> bool {
    let Some(position) = reply.windows(4).position(|window| window == b"\r\n\r\n") else { return false };
    let head = String::from_utf8_lossy(&reply[..position]);
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") { value.trim().parse::<usize>().ok() } else { None }
    });
    length.is_some_and(|length| reply.len() >= position + 4 + length)
}

/// The page target's WebSocket address from the browser's loopback target list.
pub fn page_websocket(port: u16) -> Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .with_context(|| format!("could not reach the sandboxed browser on port {port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(stream, "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")?;
    read_target(stream)
}

pub(crate) fn read_target(mut stream: impl Read) -> Result<String> {
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                reply.extend_from_slice(&chunk[..read]);
                if reply_complete(&reply) {
                    break;
                }
            }
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
            Err(error) => return Err(error).context("the sandboxed browser sent no target list"),
        }
    }
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let (head, body) = reply.split_once("\r\n\r\n").context("the sandboxed browser sent no target list")?;
    ensure!(head.starts_with("HTTP/1.1 200"), "the sandboxed browser refused its target list");
    let targets: Vec<Value> = serde_json::from_str(body).context("the sandboxed browser sent an unreadable target list")?;
    targets
        .iter()
        .find(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .and_then(|target| target.get("webSocketDebuggerUrl").and_then(Value::as_str))
        .map(str::to_owned)
        .context("The sandboxed browser has no page target")
}

/// Start one headless sandboxed browser under `root` and connect to its first page. The browser
/// gets its own user-data directory there, so it shares no profile, login or cookie with the
/// host's browsers or desktop.
pub fn launch(profile: &Path, root: &Path, wait: Duration) -> Result<Session> {
    let browser = executable(profile)
        .context("The sandboxed browser target is unavailable: install Chromium or set browser.executable")?;
    let data = root.join("profile");
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data)?;
    let mut child = Command::new(&browser)
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--mute-audio",
            "--disable-popup-blocking",
        ])
        .arg(format!("--user-data-dir={}", data.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("The sandboxed browser target is unavailable: could not start {}", browser.display()))?;
    let ready = wait_devtools_port(&data.join("DevToolsActivePort"), wait, || {
        matches!(child.try_wait(), Ok(Some(_)))
    })
    .and_then(page_websocket)
    .and_then(|url| Cdp::connect(&url));
    let cdp = match ready {
        Ok(cdp) => cdp,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let mut session = Session::over(Box::new(cdp), root);
    session.process = Some(child);
    Ok(session)
}
