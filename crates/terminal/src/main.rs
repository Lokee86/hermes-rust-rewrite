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
mod progress;
mod providers;
mod recovery;
mod release;
mod reports;
mod sessions;
mod setup;
mod shell_completion;
mod worktree;

// Even with null stdio, a long-lived gateway can inherit the original
// redirected handles and prevent the calling shell from ever observing EOF.
#[cfg(windows)]
fn isolate_pipes() -> std::io::Result<()> {
    use std::io::{stderr, stdin, stdout};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};

    for handle in [
        stdin().as_raw_handle(),
        stdout().as_raw_handle(),
        stderr().as_raw_handle(),
    ] {
        // SAFETY: these are borrowed standard handles. Only change inheritance
        // for pipes, without closing handles or touching console modes.
        unsafe {
            if GetFileType(handle) == FILE_TYPE_PIPE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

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
                    #[cfg(windows)]
                    isolate_pipes()?;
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
