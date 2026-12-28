//! Device sign-in delegates verification, polling, token rotation and storage to the engine.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::Path,
    process::{Command, Stdio},
};

fn remote() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|key| env::var_os(key).is_some())
}

fn open_browser(url: &str) -> bool {
    if remote() {
        return false;
    }
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("/usr/bin/open")
    } else if cfg!(windows) {
        let mut c = Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        if env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none() {
            return false;
        }
        Command::new("xdg-open")
    };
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
    if open_browser(url) {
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

pub(super) async fn login(root: &Path, id: &str, title: &str) -> Result<()> {
    let portal = id == "nous";
    let available = if portal {
        root.join("portal-oauth.json").is_file() && mercury_engine::portal::is_available()
    } else {
        mercury_engine::accounts::status(id).logged_in
    };
    if available {
        let steps = [
            ("Use current sign-in", "", "reuse"),
            ("Sign in again", "", "login"),
        ];
        if super::picker::choose(title, &steps, 0)? == 0 {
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
    fn remote_instructions_show_code_and_link_and_reject_control_sequences() {
        let url = "https://portal.nousresearch.com/device";
        let msg = instructions(url, "ABCD-1234", false).unwrap();
        assert!(msg.contains(url) && msg.contains("ABCD-1234") && msg.contains("your own device"));
        assert!(instructions(url, "bad\x1b[2J", false).is_err());
        assert!(instructions("file:///tmp/invalid", "1234", true).is_err());
    }
}
