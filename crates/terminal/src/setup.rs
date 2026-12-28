//! Profile-scoped defaults. Never collect or persist credentials in this file.
use crate::providers::PRESETS;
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
    pub tui: bool,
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

fn choose(label: &str, limit: usize) -> Result<usize> {
    loop {
        let answer = ask(label)?;
        if answer.is_empty() {
            return Ok(1);
        }
        if let Ok(choice) = answer.parse::<usize>()
            && (1..=limit).contains(&choice)
        {
            return Ok(choice);
        }
        eprintln!("     Choose 1–{limit} or press Enter for 1.");
    }
}

fn route() -> Result<Option<(String, String)>> {
    eprintln!("\n  02   Provider\n\n     1   Use the current gateway settings");
    for (i, (name, _, key)) in PRESETS.iter().enumerate() {
        let ready = std::env::var(key).is_ok_and(|v| !v.trim().is_empty());
        eprintln!(
            "     {}   {name:12}  {key}{}",
            i + 2,
            if ready { "  ✓" } else { "" }
        );
    }
    eprintln!(
        "\n     Named providers may charge for API usage.\n     Claude API billing is separate from Pro and Max.\n"
    );
    let choice = choose("Provider [1]", PRESETS.len() + 1)?;
    if choice == 1 {
        return Ok(None);
    }
    let (name, _, key) = PRESETS[choice - 2];
    if !std::env::var(key).is_ok_and(|v| !v.trim().is_empty()) {
        eprintln!("     Set {key} in your shell before starting chat.");
    }
    eprintln!("     Enter a model ID only. Never paste an API key here.");
    let model = ask("Model")?;
    ensure!(
        !model.is_empty()
            && !model.contains(char::is_control)
            && !model.starts_with("sk-")
            && !model.contains(char::is_whitespace),
        "Enter a valid model ID"
    );
    Ok(Some((name.into(), model)))
}

pub fn run(root: &Path, profile: &str) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "Run setup in an interactive terminal"
    );
    brand("Setup");
    eprintln!(
        "     Profile  ·  {profile}\n\n  01   Launch mode\n\n     1   Chat          Simple command line\n     2   Full screen   Scrollback and keyboard controls\n"
    );
    let tui = choose("Launch mode [1]", 2)? == 2;
    let route = route()?;
    eprintln!(
        "\n  03   Review\n\n     Launch     {}",
        if tui { "Full screen" } else { "Chat" }
    );
    if let Some((name, model)) = &route {
        eprintln!(
            "     Provider   {name}  ·  {model}\n     Starting a new chat can reconfigure this profile's gateway."
        );
    } else {
        eprintln!("     Provider   Current gateway");
    }
    eprintln!("     No keys are saved. Setup sends no prompts.\n");
    if !matches!(
        ask("Save settings and enable the short command if free? [y/N]")?
            .to_ascii_lowercase()
            .as_str(),
        "y" | "yes"
    ) {
        eprintln!("     Cancelled. No settings changed.");
        return Ok(());
    }
    Preferences { tui, route }.save(root)?;
    let cmd = crate::launcher::link();
    eprintln!("\n  ✓  Ready   ·   {cmd}\n");
    if cmd != "mercury" {
        eprintln!("     Short command unavailable. Use mercury-cli.\n");
    }
    eprintln!(
        "     {cmd} chat     Command line\n     {cmd} tui      Full screen\n     {cmd} setup    Preferences\n     {cmd} update   Update both\n"
    );
    Ok(())
}
