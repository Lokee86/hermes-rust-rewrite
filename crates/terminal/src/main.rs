//! Mercury's native terminal assembly shares the stock profile gateway.
// A consumer such as head can finish before the listing does. Handle
// only a closed output pipe here. Other I/O failures must still surface.
macro_rules! output_line {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(error)=writeln!(std::io::stdout().lock(),$($arg)*) {
            if error.kind()==std::io::ErrorKind::BrokenPipe {return Ok(());}
            return Err(error.into());
        }
    }};
}

mod banner;
mod bridge;
mod cli;
mod client;
mod display;
mod launcher;
mod line_input;
mod operations;
mod plugins;
mod progress;
mod providers;
mod recovery;
mod release;
mod reports;
mod sessions;
mod setup;
mod shell_completion;
mod worktree;

#[cfg(windows)]
#[path = "pipes.windows.rs"]
mod pipes;

fn main() -> std::process::ExitCode {
    let gateway = std::env::args_os().nth(1).is_some_and(|s| s == "gateway");
    // SAFETY: like the Desktop entry point, this runs before starting any threads.
    unsafe {
        mercury_gateway::capture_report_environment(gateway);
        if gateway {
            let installed =
                plugins::installed_host(std::env::consts::OS, std::env::var_os("LOCALAPPDATA"));
            let configured = mercury_engine::environment::var_os("MERCURY_PYTHON_HOST");
            let bundled = mercury_engine::plugins::python_host();
            if let Some(host) = plugins::desktop_host(configured, bundled, installed) {
                std::env::set_var("MERCURY_PYTHON_HOST", host);
            }
        }
    }
    mercury_cliproxyapi_plugin::register();
    match run(gateway) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Mercury: {}", cli::terminal_text(&error.to_string()));
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(gateway: bool) -> std::io::Result<()> {
    // The shared dispatcher prints dependency notices and exits before CLI parsing.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--licenses")
    {
        output_line!(
            "{}\n{}",
            include_str!("../../../LICENSE"),
            include_str!("../../../LICENSE-UPSTREAM-AGENT")
        );
    }
    mercury_gateway::register_model_providers().map_err(std::io::Error::other)?;
    if let Some(code) = mercury_gateway::owner::dispatch_role() {
        std::process::exit(code);
    }
    // The gateway runs separately. Terminal I/O only needs one executor thread.
    let mut builder = if gateway {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    builder.enable_all().build().and_then(|runtime| {
        runtime
            .block_on(async {
                if gateway {
                    mercury_gateway::owner::serve(std::env::args().skip(2)).await
                } else {
                    #[cfg(windows)]
                    pipes::isolate_pipes()?;
                    cli::run().await
                }
            })
            .map_err(std::io::Error::other)
    })
}
