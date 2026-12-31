//! Opt-in runner for a trusted local profile. No persistent chat or listener.
use anyhow::{Context, Result, ensure};
use mercury_engine::CancellationToken;
use mercury_moa_plugin::Presets;
use std::{io::Read, path::PathBuf};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let home = PathBuf::from(args.next().context("Expected profile directory")?).canonicalize()?;
    let name = args
        .next()
        .map(|s| {
            s.into_string()
                .map_err(|_| anyhow::anyhow!("Invalid preset name"))
        })
        .transpose()?;
    ensure!(
        args.next().is_none(),
        "Expected profile directory and optional preset name"
    );
    let presets = Presets::load(&home)?;
    let mut input = String::new();
    std::io::stdin().take(32769).read_to_string(&mut input)?;
    let report = presets
        .run(&home, name.as_deref(), &input, &CancellationToken::new())
        .await?;
    println!("{}", serde_json::to_string(&report)?);
    ensure!(report.answer.is_some(), "No aggregate answer");
    Ok(())
}
