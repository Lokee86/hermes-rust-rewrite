//! `@` references in a prompt (agent/context_references.py): `@file:path[:a-b]`,
//! `@folder:path`, `@diff`, `@staged`, `@git:N` and `@url:https://…`. Each is
//! expanded once when the message is sent and frozen on the turn
//! (`Turn::context`), so later rounds resend identical bytes.
use crate::migration_files::ProfileHomes;
use std::{fmt::Write as _, path::{Path, PathBuf}, process::Command, sync::LazyLock, time::Duration};

const MAX_REFS: usize = 16;
const MAX_FILE_BYTES: u64 = 400 * 1024;
const MAX_URL_BYTES: usize = 400 * 1024;
/// Credential locations under the user's home that a reference never reads. The desktop refuses the
/// same locations for artifacts.
pub const SENSITIVE: &[&str] = &[".ssh", ".bashrc", ".zshrc", ".profile", ".bash_profile", ".zprofile", ".netrc", ".pgpass", ".npmrc", ".pypirc", ".mercury/.env", ".mercury/auth.json", ".hermes/.env", ".hermes/auth.json", ".aws", ".gnupg", ".config/gh"];

static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
    r#"(?:^|[^\w/])@(?:(?P<simple>diff|staged)\b|(?P<kind>file|folder|git|url):(?P<value>(?:`[^`\n]+`|"[^"\n]+"|'[^'\n]+')(?::\d+(?:-\d+)?)?|\S+))"#).unwrap());

static PLUGIN_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
    r#"(?:^|[^\w/])@(?P<kind>[a-z0-9][a-z0-9._-]{0,63}):(?P<value>`[^`\n]+`|"[^"\n]+"|'[^'\n]+'|\S+)"#
).unwrap());

#[derive(Debug, Clone, PartialEq)]
pub struct Reference { pub raw: String, pub kind: String, pub value: String }

pub fn parse(prompt: &str) -> Vec<Reference> {
    PATTERN.captures_iter(prompt).take(MAX_REFS).map(|c| {
        let (kind, value) = match c.name("simple") { Some(s) => (s.as_str().to_owned(), String::new()), None => (c["kind"].to_owned(), trim_value(&c["value"])) };
        let raw = if value.is_empty() { format!("@{kind}") } else { format!("@{kind}:{value}") };
        Reference { raw, kind, value }
    }).collect()
}

pub(crate) fn parse_plugins(prompt: &str) -> Vec<Reference> {
    PLUGIN_PATTERN.captures_iter(prompt).filter_map(|capture| {
        let kind = &capture["kind"];
        if matches!(kind, "diff" | "staged" | "file" | "folder" | "git" | "url" | "skill" | "prompt") {
            return None;
        }
        let value = trim_value(&capture["value"]);
        let target = ['`', '"', '\''].into_iter().find_map(|quote| {
            value.strip_prefix(quote)?.strip_suffix(quote)
        }).unwrap_or(&value);
        Some(Reference { raw: format!("@{kind}:{value}"), kind: kind.into(), value: target.into() })
    }).take(MAX_REFS).collect()
}
/// `text` with its references made inert, for text the user did not write (a webhook's payload):
/// a word joiner after each `@` keeps the text readable and stops it reading files or links.
pub fn inert(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for found in PATTERN.find_iter(text) {
        let at = found.start() + found.as_str().find('@').expect("a reference starts with @") + 1;
        out.push_str(&text[copied..at]);
        out.push('\u{2060}');
        copied = at;
    }
    out.push_str(&text[copied..]);
    out
}
fn trim_value(value: &str) -> String {
    let mut v = value.trim_end_matches([',', '.', ';', '!', '?']).to_owned();
    for (close, open) in [(')', '('), (']', '['), ('}', '{')] {
        if v.ends_with(close) && v.matches(close).count() > v.matches(open).count() { v.pop(); }
    }
    v
}
/// `path[:start[-end]]`, the path possibly quoted.
fn file_value(value: &str) -> (String, Option<usize>, Option<usize>) {
    let quoted = ['`', '"', '\''].iter().find_map(|q| value.strip_prefix(*q).and_then(|rest| rest.find(*q).map(|end| (rest[..end].to_owned(), &rest[end + 1..]))));
    let (path, tail) = match quoted { Some((p, t)) => (p, t.to_owned()), None => match value.rsplit_once(':') {
        Some((p, r)) if !r.is_empty() && r.split('-').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) => (p.to_owned(), format!(":{r}")),
        _ => (value.to_owned(), String::new()) } };
    let mut range = tail.trim_start_matches(':').split('-').filter_map(|n| n.parse().ok());
    (path, range.next(), range.next())
}

fn resolve(workspace: &Path, target: &str, homes: &ProfileHomes) -> Result<PathBuf, String> {
    let expanded = match target.strip_prefix("~/") { Some(rest) => directories::BaseDirs::new().map(|d| d.home_dir().join(rest)).ok_or("no home directory")?, None => PathBuf::from(target) };
    let path = if expanded.is_absolute() { expanded } else { workspace.join(expanded) };
    let resolved = path.canonicalize().map_err(|_| "not found".to_owned())?;
    if homes.contains_migration_file(&resolved) || homes.contains_migration_file(&path) {
        return Err("refused: that path holds private backend migration data".into());
    }
    let path = resolved;
    // Compare canonical forms: on Windows the resolved path is `\\?\C:\…` and a plain home folder
    // never prefixes it.
    if let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) {
        let home = home.canonicalize().unwrap_or(home);
        if SENSITIVE.iter().any(|s| path.starts_with(home.join(s))) { return Err("refused: that path holds credentials".into()); }
    }
    Ok(path)
}

fn tokens(text: &str) -> usize { text.len().div_ceil(4) }
fn fence(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "rs" => "rust", "py" => "python", "ts" | "tsx" => "typescript", "js" | "jsx" => "javascript", "json" => "json", "md" => "markdown",
        "toml" => "toml", "yaml" | "yml" => "yaml", "sh" => "bash", "html" => "html", "css" => "css", "go" => "go", "swift" => "swift", _ => "",
    }
}

fn expand_file(r: &Reference, workspace: &Path, allow_placeholder: bool, homes: &ProfileHomes) -> Result<String, String> {
    let (target, start, end) = file_value(&r.value);
    let path = resolve(workspace, &target, homes)?;
    if !path.is_file() { return Err("path is not a file".into()); }
    let size = path.metadata().map_err(|e| e.to_string())?.len();
    // Look before reading: a large log or binary must not be loaded whole just to be refused.
    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(&file, 8192), &mut head).map_err(|e| e.to_string())?;
    if head.contains(&0) {
        if !allow_placeholder { return Err("select text from the file instead of a binary source".into()); }
        return Ok(format!("📄 {} (binary file, {size} bytes — not inlined; use the file tools)", r.raw));
    }
    if size > MAX_FILE_BYTES && start.is_none() {
        if !allow_placeholder { return Err("select a line range within this file".into()); }
        return Ok(format!("📄 {} (~{} tokens — too large to inline; read it with the file tools)", r.raw, size / 4));
    }
    let body = match start {
        // A range reads only up to its last line, and inlines at most the size limit.
        Some(a) => {
            let mut reader = std::io::BufReader::new(std::fs::File::open(&path).map_err(|e| e.to_string())?);
            let (first, last) = (a.max(1), end.unwrap_or(a).max(a.max(1)));
            let (mut lines, mut kept, mut line, mut number) = (Vec::new(), 0u64, Vec::new(), 0);
            while number < last && kept <= MAX_FILE_BYTES {
                if !read_line_capped(&mut reader, &mut line, MAX_FILE_BYTES as usize).map_err(|e| e.to_string())? { break; }
                number += 1;
                if number >= first {
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim_end_matches(['\n', '\r']);
                    let text = if number == 1 { text.trim_start_matches('\u{feff}') } else { text };
                    kept += text.len() as u64;
                    lines.push(format!("{:>5} {text}", number));
                }
            }
            lines.join("\n")
        }
        None => {
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_owned()
        }
    };
    Ok(format!("📄 {} ({} tokens)\n```{}\n{body}\n```", r.raw, tokens(&body), fence(&path)))
}

/// The next line, keeping at most `cap` bytes of it: one enormous line (a minified bundle, a log
/// without newlines) is skipped through rather than held whole. False at end of file.
fn read_line_capped(reader: &mut impl std::io::BufRead, line: &mut Vec<u8>, cap: usize) -> std::io::Result<bool> {
    line.clear();
    let mut read_any = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() { return Ok(read_any); }
        read_any = true;
        let (chunk, ends) = match buffer.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&buffer[..=end], true),
            None => (buffer, false),
        };
        let room = cap.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..chunk.len().min(room)]);
        let used = chunk.len();
        reader.consume(used);
        if ends { return Ok(true); }
    }
}

fn expand_folder(r: &Reference, workspace: &Path, homes: &ProfileHomes) -> Result<String, String> {
    let path = resolve(workspace, &file_value(&r.value).0, homes)?;
    if !path.is_dir() { return Err("path is not a folder".into()); }
    let mut lines = vec![format!("{}/", path.strip_prefix(workspace).unwrap_or(&path).display())];
    let mut count = 0;
    fn walk(dir: &Path, depth: usize, lines: &mut Vec<String>, count: &mut usize, homes: &ProfileHomes) {
        let Ok(read) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = read.flatten().filter(|e| { let n = e.file_name(); let n = n.to_string_lossy(); !n.starts_with('.') && !matches!(n.as_ref(), "node_modules" | "target" | "__pycache__" | "dist" | "build") }).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if homes.contains_migration_file(&entry.path()) { continue; }
            if *count >= 200 { return; }
            *count += 1;
            let indent = "  ".repeat(depth);
            let kind = entry.file_type();
            if kind.as_ref().is_ok_and(|k| k.is_dir()) {
                lines.push(format!("{indent}- {}/", entry.file_name().to_string_lossy()));
                if depth < 2 { walk(&entry.path(), depth + 1, lines, count, homes); }
            } else {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                lines.push(format!("{indent}- {} ({size} bytes)", entry.file_name().to_string_lossy()));
            }
        }
    }
    walk(&path, 0, &mut lines, &mut count, homes);
    if count >= 200 { lines.push("- ...".into()); }
    let listing = lines.join("\n");
    Ok(format!("📁 {} ({} tokens)\n{listing}", r.raw, tokens(&listing)))
}

/// Git with only the repository's own config, and none of its code-running settings.
fn git_without_code(workspace: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(workspace).env("GIT_TERMINAL_PROMPT", "0").env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .args(["--no-pager", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "diff.external=", "-c", "core.pager=cat"]);
    command
}

/// `filter.<driver>` for every filter driver the repository configures. Reading config runs nothing.
fn filter_drivers(workspace: &Path) -> Vec<String> {
    let Ok(output) = git_without_code(workspace).args(["config", "--null", "--name-only", "--get-regexp", r"^filter\..*\.(clean|smudge|process)$"]).output() else {
        return Vec::new();
    };
    let mut drivers: Vec<String> = String::from_utf8_lossy(&output.stdout).split('\0')
        .filter_map(|name| name.rsplit_once('.').map(|(driver, _)| driver.to_owned()))
        .filter(|driver| !driver.is_empty())
        .collect();
    drivers.sort();
    drivers.dedup();
    drivers
}

fn expand_git(r: &Reference, workspace: &Path) -> Result<String, String> {
    let args: Vec<String> = match r.kind.as_str() {
        "diff" => vec!["diff".into()],
        "staged" => vec!["diff".into(), "--staged".into()],
        _ => vec!["log".into(), format!("-{}", r.value.parse::<u32>().unwrap_or(1).clamp(1, 10)), "-p".into()],
    };
    // Repository config must never run code: no hooks, fsmonitor, external diff or textconv,
    // and no clean/process filter, which a working-tree diff would otherwise run.
    let mut command = git_without_code(workspace);
    for driver in filter_drivers(workspace) {
        for setting in ["clean=", "smudge=", "process=", "required=false"] {
            command.arg("-c").arg(format!("{driver}.{setting}"));
        }
    }
    command.args(&args);
    if args[0] == "diff" || args[0] == "log" { command.args(["--no-ext-diff", "--no-textconv"]); }
    let output = command.output().map_err(|_| "git is not available".to_owned())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).trim().chars().take(300).collect()); }
    let mut text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() { text = "(no output)".into(); }
    if text.len() > MAX_FILE_BYTES as usize { let mut cut = MAX_FILE_BYTES as usize; while !text.is_char_boundary(cut) { cut -= 1; } text.truncate(cut); text.push_str("\n… (truncated)"); }
    Ok(format!("🧾 git {} ({} tokens)\n```diff\n{text}\n```", args.join(" "), tokens(&text)))
}

/// Whether an address is not on the public internet. NAT64 addresses (64:ff9b::/96) are judged by
/// the IPv4 address they carry.
fn private(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast()
                || a == 0 || a >= 240 // this network; reserved
                || (a == 100 && (b & 0xc0) == 64) // shared address space (carrier NAT)
                || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
                || (a == 198 && (b & 0xfe) == 18) // benchmarking
        }
        std::net::IpAddr::V6(ip) => {
            let segments = ip.segments();
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [a, b, c, d] = ip.octets()[12..] else { unreachable!() };
                return private(std::net::Ipv4Addr::new(a, b, c, d).into());
            }
            ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
        }
    }
}

/// The host a link names and the public addresses it resolves to. Refuses a non-http(s)
/// scheme, embedded credentials or any private address, so a caller that pins the returned
/// addresses cannot be steered onto the local network.
pub(crate) async fn public_addresses(
    url: &reqwest::Url,
) -> Result<(String, Vec<std::net::SocketAddr>), String> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("only plain http(s) links are fetched".into());
    }
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<_> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| "could not resolve host".to_owned())?
        .collect();
    if addrs.iter().any(|addr| private(addr.ip())) {
        return Err("refused: that link points at a private network address".into());
    }
    Ok((host, addrs))
}

/// GET a public page. Every hop's host is resolved, refused if any of its addresses is private,
/// and connected to at the addresses that were checked. Returns the text and whether it is HTML.
async fn get_public(address: &str) -> Result<(String, bool), String> {
    let mut url = reqwest::Url::parse(address).map_err(|_| "invalid URL".to_owned())?;
    for _ in 0..4 {
        if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() { return Err("only plain http(s) links are fetched".into()); }
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_owned();
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs: Vec<_> = tokio::net::lookup_host((host.as_str(), port)).await.map_err(|_| "could not resolve host".to_owned())?.collect();
        if addrs.iter().any(|addr| private(addr.ip())) { return Err("refused: that link points at a private network address".into()); }
        let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).no_proxy()
            .resolve_to_addrs(&host, &addrs).user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"))).build().map_err(|e| e.to_string())?;
        let mut response = client.get(url.clone()).send().await.map_err(|e| format!("fetch failed: {e}"))?;
        if response.status().is_redirection() {
            let next = response.headers().get("location").and_then(|v| v.to_str().ok()).ok_or("redirect without a destination")?;
            url = url.join(next).map_err(|_| "invalid redirect".to_owned())?;
            continue;
        }
        if !response.status().is_success() { return Err(format!("HTTP {}", response.status())); }
        let html = response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("html"));
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_URL_BYTES * 4 { break; }
        }
        return Ok((String::from_utf8_lossy(&bytes).into_owned(), html));
    }
    Err("too many redirects".into())
}

/// A public page's body, unchanged (cron monitors compare it).
pub(crate) async fn fetch_public(url: &str) -> Result<String, String> {
    get_public(url).await.map(|(text, _)| text)
}

async fn expand_url(r: &Reference) -> Result<String, String> {
    let (raw, html) = get_public(&r.value).await?;
    page(r, raw, html)
}

/// A fetched page as its reference block, cut to the size limit.
fn page(r: &Reference, raw: String, html: bool) -> Result<String, String> {
    let mut text = if html { html_text(&raw) } else { raw };
    if text.trim().is_empty() { return Err("no content extracted".into()); }
    if text.len() > MAX_URL_BYTES {
        text.truncate(text.floor_char_boundary(MAX_URL_BYTES));
        text.push_str("\n… (truncated)");
    }
    // The HTML formatter already trims normal whitespace. A leading indent can belong to <pre>.
    let body = if html { text.as_str() } else { text.trim() };
    Ok(format!("🌐 {} ({} tokens)\n{body}", r.raw, tokens(&text)))
}

/// Parse the page once so character references, quoted attributes and table cells retain their meaning.
pub(crate) fn html_text(html: &str) -> String {
    let page = dom_query::Document::from(html);
    page.select("head, script, style, noscript, svg, template").remove();
    // Inside <pre> the formatter reads descendant text without interpreting <br>.
    page.select("pre br").set_text("\n");
    page.formatted_text().to_string()
}

/// The context block appended to the prompt for the model, or "" when it has no references.
async fn expand_references(
    prompt: &str,
    workspace: &Path,
    profile_root: &Path,
    allow_file_placeholders: bool,
) -> (Vec<String>, Vec<String>) {
    let refs = parse(prompt);
    let (mut blocks, mut warnings) = (vec![], vec![]);
    let homes = std::cell::OnceCell::new();
    let profile_homes = || {
        let mut homes = ProfileHomes::configured();
        homes.include(profile_root);
        homes
    };
    for r in &refs {
        let result = match r.kind.as_str() {
            "file" => expand_file(r, workspace, allow_file_placeholders, homes.get_or_init(profile_homes)),
            "folder" => expand_folder(r, workspace, homes.get_or_init(profile_homes)),
            "diff" | "staged" | "git" => expand_git(r, workspace),
            "url" => expand_url(r).await,
            _ => Err("unsupported reference type".into()),
        };
        match result { Ok(block) => blocks.push(block), Err(e) => warnings.push(format!("{}: {e}", r.raw)) }
    }
    (blocks, warnings)
}

/// Resolve the source references of an explicit drafting request as one selection.
pub async fn expand_selected(
    prompt: &str,
    workspace: &Path,
    profile_root: &Path,
) -> Result<String, String> {
    if PATTERN.captures_iter(prompt).take(MAX_REFS + 1).count() > MAX_REFS {
        return Err(format!("Select at most {MAX_REFS} sources for one draft"));
    }
    let (blocks, warnings) = expand_references(prompt, workspace, profile_root, false).await;
    if warnings.is_empty() {
        Ok(blocks.join("\n\n"))
    } else {
        Err(warnings.join("\n"))
    }
}

pub async fn expand(prompt: &str, workspace: &Path, profile_root: &Path) -> String {
    let (blocks, warnings) = expand_references(prompt, workspace, profile_root, true).await;
    let mut out = String::new();
    if !warnings.is_empty() { let _ = write!(out, "\n\n--- Context Warnings ---\n{}", warnings.iter().map(|w| format!("- {w}")).collect::<Vec<_>>().join("\n")); }
    if !blocks.is_empty() { let _ = write!(out, "\n\n--- Attached Context ---\n\n{}", blocks.join("\n\n")); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prompt_and_skill_references_use_the_selected_profile_home() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("custom-profile");
        std::fs::create_dir_all(selected.join("backend_migration")).unwrap();
        std::fs::create_dir_all(selected.join("project/first/second/too-deep")).unwrap();

        let prompt = "@folder:custom-profile";
        let attached = expand(prompt, root.path(), &selected).await;
        let drafted = expand_selected(prompt, root.path(), &selected).await.unwrap();
        for listing in [attached, drafted] {
            assert!(listing.contains("project/"), "{listing}");
            assert!(listing.contains("second/"), "{listing}");
            assert!(!listing.contains("too-deep"), "{listing}");
            assert!(!listing.contains("backend_migration"), "{listing}");
        }
    }

    #[test]
    fn references_leave_migration_backups_out_of_profile_listings_and_prompts() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let mut homes = ProfileHomes::default();
        homes.include(&home);
        for base in ["profiles/work", "project"] {
            let dir = home.join(base).join("backend_migration");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("notes"), "fixture").unwrap();
        }
        let reference = |value: &str| Reference { raw: value.into(), kind: "file".into(), value: value.into() };
        assert!(expand_file(&reference("profiles/work/backend_migration/notes"), &home, true, &homes).is_err());
        let folder = expand_folder(&reference("profiles/work"), &home, &homes).unwrap();
        assert!(!folder.contains("backend_migration"));
        assert!(expand_file(&reference("project/backend_migration/notes"), &home, true, &homes).unwrap().contains("fixture"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join("profiles/work/backend_migration/notes"), home.join("alias")).unwrap();
            assert!(expand_file(&reference("alias"), &home, true, &homes).is_err());
        }
    }

    #[test]
    fn a_large_file_is_refused_whole_and_read_by_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = String::from("\u{feff}first line\r\nsecond line\n");
        while big.len() < 2 * MAX_FILE_BYTES as usize { big.push_str("filler line\n"); }
        std::fs::write(dir.path().join("app.log"), &big).unwrap();
        let reference = |value: &str| Reference { raw: format!("@file:{value}"), kind: "file".into(), value: value.into() };
        assert!(expand_file(&reference("app.log"), dir.path(), true, &ProfileHomes::default()).unwrap().contains("too large to inline"));
        let lines = expand_file(&reference("app.log:1-2"), dir.path(), true, &ProfileHomes::default()).unwrap();
        assert!(lines.contains("    1 first line\n    2 second line"), "{lines}");
        assert!(!lines.contains("filler"));
        let mut huge = vec![b'x'; 3 * MAX_FILE_BYTES as usize];
        huge.extend_from_slice(b"\nafter\n");
        let mut reader = std::io::BufReader::new(huge.as_slice());
        let mut line = Vec::new();
        assert!(read_line_capped(&mut reader, &mut line, MAX_FILE_BYTES as usize).unwrap());
        assert_eq!(line.len(), MAX_FILE_BYTES as usize, "a huge line is held only up to the cap");
        assert!(read_line_capped(&mut reader, &mut line, MAX_FILE_BYTES as usize).unwrap());
        assert_eq!(line, b"after\n", "and reading goes on after it");
    }
    #[test]
    fn a_diff_reference_runs_no_filter_the_repository_configures() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").current_dir(dir.path()).env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1").args(args).output().unwrap().status.success(), "{args:?}");
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.invalid"]);
        git(&["config", "user.name", "T"]);
        std::fs::write(dir.path().join("f.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join(".gitattributes"), "f.txt filter=x\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "start"]);
        let marker = dir.path().join("ran");
        git(&["config", "filter.x.clean", &format!("touch '{}'; cat", marker.display())]);
        std::fs::write(dir.path().join("f.txt"), "two\n").unwrap();
        let reference = Reference { raw: "@diff".into(), kind: "diff".into(), value: String::new() };
        let shown = expand_git(&reference, dir.path()).unwrap();
        assert!(!marker.exists(), "the repository's clean filter must not run");
        assert!(shown.contains("+two"), "{shown}");
    }

    #[test]
    fn parses_the_mercury_reference_grammar() {
        let refs = parse("look at @file:src/main.rs:10-20, @folder:docs and @diff; also @git:3 @url:https://example.com/a. not me@file:x");
        let raw: Vec<_> = refs.iter().map(|r| r.raw.as_str()).collect();
        assert_eq!(raw, ["@file:src/main.rs:10-20", "@folder:docs", "@diff", "@git:3", "@url:https://example.com/a"]);
        assert_eq!(file_value("src/main.rs:10-20"), ("src/main.rs".into(), Some(10), Some(20)));
        assert_eq!(file_value("\"my file.rs\":5"), ("my file.rs".into(), Some(5), None));
        assert_eq!(parse("@file:\"a b.txt\"")[0].value, "\"a b.txt\"");
        assert_eq!(parse("(see @file:x.rs)")[0].value, "x.rs");
    }
    #[test]
    fn inert_text_keeps_its_words_and_reads_nothing() {
        let text = "deploy @file:/etc/hosts and @diff, see @url:http://example.com/x; mail me@file:x or ops@example.com";
        let safe = inert(text);
        assert!(parse(&safe).is_empty(), "{safe}");
        assert_eq!(safe.replace('\u{2060}', ""), text);
        assert_eq!(inert("plain text"), "plain text");
        assert_eq!(inert("@staged"), "@\u{2060}staged");
    }
    #[tokio::test]
    async fn public_links_refuse_each_credential_or_scheme_violation_before_lookup() {
        for input in ["ftp://127.0.0.1/", "https://user@127.0.0.1/", "http://:pwd@127.0.0.1/"] {
            let url = reqwest::Url::parse(input).unwrap();
            assert_eq!(public_addresses(&url).await.unwrap_err(), "only plain http(s) links are fetched");
        }
    }

    #[test]
    fn addresses_off_the_public_internet_are_private() {
        for address in ["127.0.0.1", "10.1.2.3", "100.64.0.1", "169.254.169.254", "192.0.0.8", "198.18.0.1", "224.0.0.251", "240.0.0.1",
            "255.255.255.255", "0.0.0.0", "::1", "::", "fe80::1", "fd00::1", "ff02::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe"] {
            assert!(private(address.parse().unwrap()), "{address}");
        }
        for address in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111", "64:ff9b::101:101"] {
            assert!(!private(address.parse().unwrap()), "{address}");
        }
    }
    #[tokio::test]
    async fn expands_files_folders_and_ranges_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2]).unwrap();
        let out = expand("@file:src/a.rs:2-3 @folder:src @file:blob.bin @file:missing.rs", dir.path(), dir.path()).await;
        assert!(out.contains("--- Attached Context ---"));
        assert!(out.contains("    2 two\n    3 three") && !out.contains("four"), "{out}");
        assert!(out.contains("```rust"));
        assert!(out.contains("- a.rs (19 bytes)"));
        assert!(out.contains("binary file"));
        assert!(out.contains("--- Context Warnings ---\n- @file:missing.rs: not found"));
        assert_eq!(expand("plain text", dir.path(), dir.path()).await, "");
        assert!(html_text("<html><head><title>x</title></head><body><script>bad()</script><p>Hi&amp;bye</p></body></html>").contains("Hi&bye"));
        assert!(expand_url(&Reference { raw: "@url:http://127.0.0.1/".into(), kind: "url".into(), value: "http://127.0.0.1/".into() }).await.unwrap_err().contains("private"));
    }

    #[test]
    fn a_page_reference_keeps_the_source_and_readable_html_text() {
        let reference = parse("Compare @url:https://example.test/guide?v=2").pop().unwrap();
        let html = r#"<html><head><script>ignored()</script><title>Hidden title</title></head>
            <body><h1 title="A > B">Launch &#x1F680;</h1>
            <p>Write &amp;lt; for &lt;. A&nbsp;&amp;&nbsp;B pay &#8364;5.</p>
            <table><tr><th>Item</th><th>Count</th></tr><tr><td>Blue</td><td>12</td></tr></table>
            <p>2 < 3 and 4 > 1</p><pre>first
    second</pre>
            <style>.hidden { color: red }</style><noscript>alternative</noscript>
            <svg><title>diagram</title></svg><script>ignored()</script></body></html>"#;
        let block = page(&reference, html.into(), true).unwrap();
        let (source, body) = block.split_once('\n').unwrap();
        assert!(source.starts_with("🌐 @url:https://example.test/guide?v=2 ("));
        assert!(body.starts_with("Launch 🚀"), "{body}");
        assert!(body.contains("Write &lt; for <. A & B pay €5."), "{body}");
        assert!(body.contains("Item Count\nBlue 12"), "{body}");
        assert!(body.contains("2 < 3 and 4 > 1"), "{body}");
        assert!(body.contains("first\n    second"), "{body}");
        for hidden in ["Hidden title", "ignored()", ".hidden", "alternative", "diagram"] {
            assert!(!body.contains(hidden), "{body}");
        }
    }

    #[test]
    fn a_fetched_page_is_read_as_text_and_cut_at_the_size_limit() {
        let reference = Reference { raw: "@url:https://example.com/".into(), kind: "url".into(), value: "https://example.com/".into() };
        let page = |raw: &str, html| page(&reference, raw.to_owned(), html);
        assert_eq!(page("plain <b>text</b>", false).unwrap(), "🌐 @url:https://example.com/ (5 tokens)\nplain <b>text</b>");
        assert_eq!(page("<p>plain <b>text</b></p>", true).unwrap(), "🌐 @url:https://example.com/ (3 tokens)\nplain text");
        assert_eq!(page(" \n", false).unwrap_err(), "no content extracted");
        assert_eq!(page("<script>load()</script><template>hidden</template>", true).unwrap_err(), "no content extracted");
        assert!(page("<pre>  one<br>    two\n  three</pre>", true).unwrap().ends_with("tokens)\n  one\n    two\n  three"));
        let limit = 400 * 1024;
        let whole = "x".repeat(limit);
        assert!(page(&whole, false).unwrap().ends_with(&format!("tokens)\n{whole}")), "a page at the limit is kept whole");
        let prefix = "x".repeat(limit - 3);
        assert!(page(&format!("{prefix}🦀"), false).unwrap().ends_with(&format!("{prefix}\n… (truncated)")));
        // The limit falls inside the two-byte character, so the cut moves back to its start.
        let kept = "x".repeat(limit - 1);
        for cut in [page(&format!("{kept}é tail"), false), page(&format!("<p>{kept}&eacute; tail</p>"), true)] {
            let cut = cut.unwrap();
            assert!(cut.ends_with(&format!("tokens)\n{kept}\n… (truncated)")), "{}", &cut[cut.len() - 40..]);
        }
    }
}
