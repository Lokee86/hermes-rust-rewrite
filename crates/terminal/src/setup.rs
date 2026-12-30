//! Profile-scoped defaults. Never collect or persist credentials in this file.
mod auth;
mod picker;
mod routes;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
};

const FILE: &str = "terminal-preferences.json";

#[derive(Default, Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Preferences {
    // Accept the original launch preference without saving it again.
    #[serde(default, rename = "tui", skip_serializing)]
    _legacy_mode: bool,
    pub route: Option<(String, String)>,
}

impl Preferences {
    pub fn read(root: &Path) -> Result<Self> {
        let bytes = match fs::read(root.join(FILE)) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        serde_json::from_slice(&bytes).context("Invalid terminal preferences. Run setup again.")
    }

    fn save(&self, root: &Path) -> Result<()> {
        fs::create_dir_all(root)?;
        let mut tmp = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(root.join(FILE))?;
        Ok(())
    }
}

#[test]
fn an_unreadable_preference_path_is_not_a_new_profile() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(
        Preferences::read(root.path()).unwrap(),
        Preferences::default()
    );
    fs::create_dir(root.path().join(FILE)).unwrap();
    assert!(Preferences::read(root.path()).is_err());
}

pub fn brand(section: &str) {
    let color = io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let (gold, reset) = if color {
        ("\x1b[1;38;2;255;215;0m", "\x1b[0m")
    } else {
        ("", "")
    };
    eprintln!(
        "\n  {gold}☿  Mercury{reset}   ·   {section}   ·   v{}\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn ask(label: &str) -> Result<String> {
    eprint!("     {label}  ›  ");
    io::stderr().flush()?;
    let mut line = String::new();
    ensure!(io::stdin().read_line(&mut line)? > 0, "Setup cancelled");
    Ok(line.trim().to_owned())
}

pub async fn run(root: &Path, profile: &str) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "Run setup in an interactive terminal"
    );
    brand("Setup");
    eprintln!("     Profile  ·  {profile}\n");
    let saved = Preferences::read(root).unwrap_or_default();
    let choice = routes::choose(root, saved.route.as_ref()).await?;
    eprintln!("\n  Review\n");
    if let Some(choice) = &choice {
        choice.review();
    } else {
        eprintln!("     Provider   Current gateway");
    }
    eprintln!("     Preferences contain no keys. Setup sends no prompts.\n");
    if !matches!(
        ask("Save settings and enable the short command if free? [y/N]")?
            .to_ascii_lowercase()
            .as_str(),
        "y" | "yes"
    ) {
        eprintln!("     Cancelled. Preferences unchanged.");
        return Ok(());
    }
    let route = choice.map(|choice| choice.finish(root)).transpose()?;
    Preferences {
        route,
        ..Default::default()
    }
    .save(root)?;
    let cmd = crate::launcher::link();
    eprintln!("\n  ✓  Ready   ·   {cmd}\n");
    if cmd != "mercury" {
        eprintln!("     Short command unavailable. Use mercury-cli.\n");
    }
    eprintln!(
        "     {cmd} chat     Command line\n     {cmd} setup    Preferences\n     {cmd} update   Update CLI\n"
    );
    Ok(())
}
