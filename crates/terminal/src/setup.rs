//! Profile-scoped defaults. Never collect or persist credentials in this file.
mod picker;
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

fn route(saved: Option<&(String, String)>) -> Result<Option<(String, String)>> {
    let mut items = vec![("Current gateway", "Keep settings", "gateway")];
    items.extend(PRESETS.iter().map(|p| (p.title, p.hint(), p.id)));
    items.push(("Custom endpoint", "MERCURY_BASE_URL", "custom"));
    let initial = saved
        .and_then(|(name, _)| items.iter().position(|item| item.2 == name))
        .unwrap_or(0);
    let choice = picker::choose("02   Provider", &items, initial)?;
    if choice == 0 {
        return Ok(None);
    }
    let (_, _, name) = items[choice];
    let preset = PRESETS.get(choice - 1);
    if let Some(key) = preset.and_then(|p| p.key)
        && !std::env::var(key).is_ok_and(|v| !v.trim().is_empty())
    {
        eprintln!("     Set {key} in your shell before starting chat.");
    }
    match name {
        "custom" => eprintln!("     Set MERCURY_BASE_URL and, if needed, MERCURY_API_KEY."),
        "nous" => eprintln!("     Sign in to Nous Portal on this profile before chatting."),
        "anthropic" => eprintln!("     Claude API billing is separate from Pro and Max."),
        _ => {}
    }
    if !matches!(name, "ollama" | "lmstudio" | "llamacpp" | "vllm") {
        eprintln!("     API usage may incur charges.");
    }
    eprintln!("     Enter a model ID only. Never paste an API key here.");
    let prior = saved.filter(|(id, _)| id == name).map(|(_, m)| m.as_str());
    let mut model = ask(if prior.is_some() {
        "Model [Enter to keep saved model]"
    } else {
        "Model"
    })?;
    if model.is_empty() {
        model = prior.unwrap_or_default().to_owned();
    }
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
    eprintln!("     Profile  ·  {profile}\n");
    let saved = Preferences::read(root).unwrap_or_default();
    let modes = [
        ("Chat", "Command line", "chat"),
        ("Full screen", "Terminal UI", "tui"),
    ];
    let tui = picker::choose("01   Launch mode", &modes, usize::from(saved.tui))? == 1;
    let route = route(saved.route.as_ref())?;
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
