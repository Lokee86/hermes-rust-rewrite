//! Opt-in local OpenAI-compatible pass-through for one profile's subscription account.
mod proxy;

use anyhow::{Context, Result, ensure};
use mercury_engine::subscription::{ACCOUNTS, Credential};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::File,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitCode,
    sync::Arc,
};
use tokio::net::TcpListener;

const HELP: &str = "mercury-gateway subscription-proxy serve PROFILE | status PROFILE";
const CONFIG_FILE: &str = "subscription-proxy.json";
const MAX_CONFIG: u64 = 65536;
const DEFAULT_LISTEN: &str = "127.0.0.1:8645";

/// How one profile's account is looked up. The adapter serves one profile root.
pub(crate) type Resolver = Arc<
    dyn Fn(&Path, &str) -> Pin<Box<dyn Future<Output = Result<Credential>> + Send>> + Send + Sync,
>;

#[derive(Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
struct Selection {
    enabled: bool,
    account: String,
    listen: String,
}
impl Default for Selection {
    fn default() -> Self {
        Self { enabled: false, account: String::new(), listen: DEFAULT_LISTEN.into() }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selected {
    pub account: String,
    pub listen: SocketAddr,
}

/// The profile's own explicit opt-in. A missing, disabled or invalid selection serves nothing.
pub(crate) fn selected(root: &Path) -> Result<Option<Selected>> {
    let file = match File::open(root.join(CONFIG_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    ensure!(file.metadata()?.len() <= MAX_CONFIG, "Subscription proxy configuration exceeds 64 KiB");
    let selection: Selection = serde_json::from_reader(file.take(MAX_CONFIG))?;
    if !selection.enabled {
        return Ok(None);
    }
    ensure!(
        ACCOUNTS.contains(&selection.account.as_str()),
        "Select a supported subscription account: {}",
        ACCOUNTS.join(" or ")
    );
    let listen: SocketAddr = selection
        .listen
        .parse()
        .context("Select a numeric listen address such as 127.0.0.1:8645")?;
    ensure!(listen.ip().is_loopback(), "The subscription proxy requires a loopback address");
    Ok(Some(Selected { account: selection.account, listen }))
}

/// One profile's proxy state: its root, account, listener address and HTTP client.
pub(crate) struct State {
    pub root: PathBuf,
    pub account: String,
    pub bind: SocketAddr,
    pub client: reqwest::Client,
    pub resolve: Resolver,
}

pub(crate) fn app(root: PathBuf, selected: &Selected, client: reqwest::Client, resolve: Resolver) -> axum::Router {
    let state = Arc::new(State {
        root,
        account: selected.account.clone(),
        bind: selected.listen,
        client,
        resolve,
    });
    axum::Router::new()
        .fallback(proxy::handle)
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .with_state(state)
}

/// The upstream HTTP client: no redirect following and no environment proxy.
pub(crate) fn proxy_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"), " subscription-proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?)
}

pub(crate) fn engine_resolver() -> Resolver {
    Arc::new(|root, account| {
        let (root, account) = (root.to_owned(), account.to_owned());
        Box::pin(async move { mercury_engine::subscription::credential(&root, &account).await })
    })
}

pub(crate) fn status_json(selected: Option<&Selected>) -> Value {
    match selected {
        Some(selected) => json!({"enabled": true, "account": selected.account, "listen": selected.listen.to_string()}),
        None => json!({"enabled": false}),
    }
}

/// Serve the explicitly enabled profile until Ctrl+C. Nothing listens while the adapter is off.
pub async fn serve(mut args: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    let action = args.next().context(HELP)?;
    let root = PathBuf::from(args.next().context(HELP)?)
        .canonicalize()
        .context("Expected a profile directory")?;
    ensure!(root.is_dir(), "Expected a profile directory");
    ensure!(args.next().is_none(), HELP);
    if action == "status" {
        println!("{}", status_json(selected(&root)?.as_ref()));
        return Ok(ExitCode::SUCCESS);
    }
    ensure!(action == "serve", HELP);
    let selected = selected(&root)?.context("The subscription proxy is not enabled for this profile")?;
    let listener = TcpListener::bind(selected.listen)
        .await
        .with_context(|| format!("Could not bind {}", selected.listen))?;
    let listening = listener.local_addr()?;
    let profile = root.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    println!("{}", json!({"listening": listening.to_string(), "account": selected.account, "profile": profile}));
    serve_on(
        root,
        selected,
        listener,
        proxy_client()?,
        engine_resolver(),
        async { let _ = tokio::signal::ctrl_c().await; },
    )
    .await?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn serve_on(
    root: PathBuf,
    mut selected: Selected,
    listener: TcpListener,
    client: reqwest::Client,
    resolve: Resolver,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    selected.listen = listener.local_addr()?;
    axum::serve(listener, app(root, &selected, client, resolve))
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
