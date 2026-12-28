use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    // SAFETY: this is the binary entry point, before any runtime, plugin or worker starts.
    unsafe { mercury_gateway::capture_report_environment(true) };
    #[cfg(feature = "codex-runtime")]
    if let Some("codex-runtime") = std::env::args_os().nth(1).and_then(|arg| arg.into_string().ok()).as_deref() {
        return tokio::runtime::Runtime::new()?.block_on(mercury_codex_runtime_plugin::serve(
            std::env::args_os().skip(2),
            mercury_gateway_core::owner::uses_local_terminal,
        ));
    }
    #[cfg(feature = "subscription-proxy")]
    if let Some("subscription-proxy") =
        std::env::args_os().nth(1).and_then(|arg| arg.into_string().ok()).as_deref()
    {
        return tokio::runtime::Runtime::new()?
            .block_on(mercury_subscription_proxy_plugin::serve(std::env::args_os().skip(2)));
    }
    #[cfg(feature = "relay")]
    if let Some("relay") = std::env::args().nth(1).as_deref() {
        return tokio::runtime::Runtime::new()?.block_on(mercury_relay_plugin::cli::run(
            std::env::args().skip(2),
            async |root, client| {
                let owner = mercury_gateway::owner::discover(root)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Start the local profile gateway first"))?;
                anyhow::ensure!(owner.is_native(), "Relay requires a native profile gateway");
                owner.connect(client).await
            },
        ));
    }
    #[cfg(feature = "acp")]
    if let Some("acp") = std::env::args().nth(1).as_deref() {
        return tokio::runtime::Runtime::new()?.block_on(mercury_acp_plugin::serve(
            std::env::args().skip(2),
            async |root, client| {
                let owner = mercury_gateway::owner::discover(root)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Start the local profile gateway first"))?;
                anyhow::ensure!(owner.is_native(), "ACP requires a native profile gateway");
                owner.connect(client).await
            },
        ));
    }
    #[cfg(feature = "management")]
    if let Some("management") = std::env::args().nth(1).as_deref() {
        mercury_management_plugin::run(std::env::args().skip(2))?;
        return Ok(ExitCode::SUCCESS);
    }
    mercury_gateway::run()
}
