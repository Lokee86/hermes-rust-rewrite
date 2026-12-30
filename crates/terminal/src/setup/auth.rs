//! Device sign-in delegates verification, polling, token rotation and storage to the engine.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::Path,
    process::{Command, Stdio},
};

fn browser_command(os: &str, present: impl Fn(&str) -> bool) -> Option<Command> {
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(&present)
    {
        return None;
    }
    match os {
        "macos" => Some(Command::new("/usr/bin/open")),
        "windows" => {
            let mut cmd = Command::new("rundll32.exe");
            cmd.arg("url.dll,FileProtocolHandler");
            Some(cmd)
        }
        _ if present("DISPLAY") || present("WAYLAND_DISPLAY") => Some(Command::new("xdg-open")),
        _ => None,
    }
}

fn open_browser(mut cmd: Command, url: &str) -> bool {
    match cmd
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

// Only the engine's origin-checked, public verification URL and user code belong on screen.
fn instructions(url: &str, code: &str, opened: bool) -> Result<String> {
    ensure!(
        url.starts_with("https://")
            && !url.contains(char::is_whitespace)
            && !url.contains(char::is_control)
            && !code.trim().is_empty()
            && !code.contains(char::is_control),
        "Invalid sign-in instructions"
    );
    let intro = if opened {
        "Approve in your browser, or open this link:"
    } else {
        "Open this link in your browser on your own device:"
    };
    Ok(format!(
        "\n  {intro}\n\n  {url}\n\n  Code   {code}\n\n  Waiting for approval…  Ctrl+C cancels.\n"
    ))
}

fn show(url: &str, code: &str) -> Result<()> {
    let manual = instructions(url, code, false)?;
    if browser_command(env::consts::OS, |key| env::var_os(key).is_some())
        .is_some_and(|cmd| open_browser(cmd, url))
    {
        eprintln!("{}", instructions(url, code, true)?);
    } else {
        eprintln!("{manual}");
    }
    Ok(())
}

pub(super) fn storage(root: &Path) {
    match mercury_engine::secret::policy(root) {
        mercury_engine::secret::StoragePolicy::SystemStore => {
            eprintln!("  Mercury protects saved credentials with the system credential store.")
        }
        mercury_engine::secret::StoragePolicy::OwnerOnlyFiles { .. } => eprintln!(
            "  This host uses owner-only credential files without encryption.\n  Approve only if you trust this machine."
        ),
    }
}

fn reuse_sign_in(index: usize) -> bool {
    index == 0
}

fn portal_available(root: &Path, available: impl FnOnce() -> bool) -> bool {
    root.join("portal-oauth.json").is_file() && available()
}

#[derive(Debug, PartialEq)]
pub(super) enum SignIn {
    Portal,
    Device,
}

pub(super) fn sign_in_route(id: &str) -> Option<SignIn> {
    match id {
        "nous" => Some(SignIn::Portal),
        _ if crate::providers::device_accounts().any(|a| a.id == id) => Some(SignIn::Device),
        _ => None,
    }
}

pub(super) async fn login(root: &Path, id: &str, title: &str) -> Result<()> {
    let route = sign_in_route(id).context("Provider does not support device sign-in")?;
    let portal = matches!(route, SignIn::Portal);
    let available = if portal {
        portal_available(root, mercury_engine::portal::is_available)
    } else {
        mercury_engine::accounts::status(id).logged_in
    };
    if available {
        let steps = [
            ("Use current sign-in", "", "reuse"),
            ("Sign in again", "", "login"),
        ];
        if reuse_sign_in(super::picker::choose(title, &steps, 0)?) {
            return Ok(());
        }
    }
    eprintln!("  {title}  ·  Requesting a sign-in code…");
    storage(root);
    eprintln!("  Approval saves the sign-in in this profile even if you leave setup.");
    let start = "Could not start device sign-in. Check the connection and retry setup.";
    let finish = "Sign-in did not complete. Run setup again for a fresh code.";
    if portal {
        let login = mercury_engine::portal::begin_login().await.context(start)?;
        show(&login.verification_url, &login.user_code)?;
        login.finish(Default::default()).await.context(finish)?;
    } else {
        let login = mercury_engine::accounts::begin(id).await.context(start)?;
        show(&login.verification_url, &login.user_code)?;
        login.finish(Default::default()).await.context(finish)?;
    }
    eprintln!("  ✓  Signed in to {title}.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_launch_requires_a_local_desktop() {
        for os in ["linux", "windows", "macos"] {
            assert!(browser_command(os, |k| matches!(k, "SSH_TTY" | "DISPLAY")).is_none());
        }
        assert!(browser_command("linux", |_| false).is_none());
        for display in ["DISPLAY", "WAYLAND_DISPLAY"] {
            let cmd = browser_command("linux", |key| key == display).unwrap();
            assert_eq!(cmd.get_program(), "xdg-open");
        }
        assert_eq!(
            browser_command("macos", |_| false).unwrap().get_program(),
            "/usr/bin/open"
        );
        assert_eq!(
            browser_command("windows", |_| false).unwrap().get_program(),
            "rundll32.exe"
        );
        assert!(!open_browser(
            Command::new("missing-mercury-browser-fixture"),
            "--version"
        ));
        assert!(open_browser(Command::new("git"), "--version"));
        assert!(show("file:///bad", "code").is_err());
    }

    #[tokio::test]
    async fn account_routes_are_separate_from_api_keys() {
        assert_eq!(sign_in_route("nous"), Some(SignIn::Portal));
        assert_eq!(
            sign_in_route(crate::providers::device_accounts().next().unwrap().id),
            Some(SignIn::Device)
        );
        assert_eq!(sign_in_route("custom"), None);
        assert!(login(Path::new("."), "custom", "Custom").await.is_err());
    }

    #[test]
    fn reuse_needs_both_profile_credentials_and_a_current_login() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!portal_available(tmp.path(), || true));
        std::fs::write(tmp.path().join("portal-oauth.json"), "{}").unwrap();
        assert!(!portal_available(tmp.path(), || false));
        assert!(portal_available(tmp.path(), || true));
        assert!(reuse_sign_in(0));
        assert!(!reuse_sign_in(1));
    }

    #[test]
    fn remote_instructions_show_code_and_link_and_reject_control_sequences() {
        let url = "https://portal.nousresearch.com/device";
        let msg = instructions(url, "ABCD-1234", false).unwrap();
        assert!(msg.contains(url) && msg.contains("ABCD-1234") && msg.contains("your own device"));
        assert!(instructions(url, "bad\x1b[2J", false).is_err());
        assert!(instructions("file:///tmp/invalid", "1234", true).is_err());
    }
}
