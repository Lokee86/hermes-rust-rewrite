//! Mercury's native terminal assembly shares the stock profile gateway.
mod banner;
mod bridge;
mod cli;
mod client;
mod launcher;
mod line_input;
mod operations;
mod providers;
mod setup;
mod tui;

fn main() -> std::process::ExitCode {
    if let Some(code) = mercury_gateway::owner::dispatch_role() {
        std::process::exit(code);
    }
    // The gateway runs separately. Terminal I/O only needs one executor thread.
    let gateway = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "gateway");
    let mut builder = if gateway {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let result = builder.enable_all().build().and_then(|runtime| {
        runtime
            .block_on(async {
                let mut args = std::env::args().skip(1).peekable();
                if args.peek().is_some_and(|arg| arg == "gateway") {
                    args.next();
                    mercury_gateway::owner::serve(args).await
                } else {
                    cli::run().await
                }
            })
            .map_err(std::io::Error::other)
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Mercury: {}", cli::terminal_text(&error.to_string()));
            std::process::ExitCode::FAILURE
        }
    }
}
