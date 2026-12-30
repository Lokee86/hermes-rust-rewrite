mod admin;
mod chat;
mod client;
mod import_sessions;
mod import_profile;
mod operator;
mod service;
mod skills;
mod profile;
mod telegram;
mod password;

use super::{default_dir, discover, migration::existing_dir, restart, serve_managed, transport};
use crate::{Gateway, GatewayConfig, GatewayHost, TlsConfig};
use anyhow::{Context, Result, bail, ensure};
use mercury_engine::{Config, language::Language};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

/// Render a terminal operator failure for the gateway executable.
pub fn operator_error_json(error: &anyhow::Error) -> Option<serde_json::Value> {
    operator::error_json(error)
}

/// Handle shared command-line roles before starting the desktop or gateway.
pub fn dispatch_role() -> Option<i32> {
    #[cfg(feature = "reliquary")]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--licenses") {
        println!("{}", include_str!("../../../../RELIQUARY-NOTICE"));
        return Some(mercury_engine::herdr::dispatch_role().unwrap_or(0));
    }
    mercury_engine::herdr::dispatch_role()
}

fn help(language: Language) -> String {
    [
        language.select("Mercury gateway", "Mercury 网关", "Mercury 閘道"),
        "\n\n",
        language.select("Usage: ", "用法：", "用法："),
        "mercury-gateway [--host 127.0.0.1] [--port 8765] [--data-dir PATH] [--token-file PATH] [--allow-remote --tls-cert PATH --tls-key PATH] [--hosted-rooms]
       mercury-gateway client --url URL [--token TOKEN] [--token-file PATH] [--tls-ca PATH | --accept-cert] [--method NAME] [--params JSON]\n\n",
        language.select("Provider: ", "提供商：", "供應商："),
        "MERCURY_BASE_URL, MERCURY_MODEL, MERCURY_API_KEY\n",
        language.select(
            "Set MERCURY_PROVIDER_KIND=cliproxyapi for a CLIProxyAPI endpoint. Optional settings use MERCURY_CLIPROXYAPI_SETTINGS JSON.",
            "使用 CLIProxyAPI 端点时，请设置 MERCURY_PROVIDER_KIND=cliproxyapi。可选设置通过 MERCURY_CLIPROXYAPI_SETTINGS 传入 JSON。",
            "使用 CLIProxyAPI 端點時，請設定 MERCURY_PROVIDER_KIND=cliproxyapi。可選設定透過 MERCURY_CLIPROXYAPI_SETTINGS 傳入 JSON。",
        ),
        "\n",
        language.select(
            "Authentication: MERCURY_GATEWAY_SERVER_TOKEN or a private generated token file",
            "身份验证：MERCURY_GATEWAY_SERVER_TOKEN 或自动生成的私有令牌文件",
            "身分驗證：MERCURY_GATEWAY_SERVER_TOKEN 或自動產生的私人權杖檔案",
        ),
        "\n",
        language.select(
            "Remote mode: --allow-remote requires a non-loopback --host, --tls-cert, --tls-key, and MERCURY_DASHBOARD_SESSION_TOKEN or dashboard basic auth",
            "远程模式：使用 --allow-remote 时需设置非回环地址 --host、--tls-cert 和 --tls-key，并使用 MERCURY_DASHBOARD_SESSION_TOKEN 或控制面板的基本身份验证。",
            "遠端模式：使用 --allow-remote 時需設定非迴路位址 --host、--tls-cert 和 --tls-key，並使用 MERCURY_DASHBOARD_SESSION_TOKEN 或控制台的基本身分驗證。",
        ),
        "\n",
        language.select(
            "Client token: MERCURY_DASHBOARD_SESSION_TOKEN or MERCURY_GATEWAY_TOKEN",
            "客户端令牌：MERCURY_DASHBOARD_SESSION_TOKEN 或 MERCURY_GATEWAY_TOKEN",
            "用戶端權杖：MERCURY_DASHBOARD_SESSION_TOKEN 或 MERCURY_GATEWAY_TOKEN",
        ),
        "\n",
        language.select("Hosted rooms require --hosted-rooms.", "托管聊天室需要 --hosted-rooms。", "託管聊天室需要 --hosted-rooms。"),
        "\n",
        language.select("Supports a documented subset of the upstream legacy and ", "支持文档列出的部分上游旧版协议和 ", "支援文件列出的部分上游舊版協定和 "),
        "hermes-gateway-v1 WebSocket",
        language.select(" protocols.", " 协议。", " 協定。"),
        "\n",
        language.select("Use rpc.discover for the supported method list.", "使用 rpc.discover 查看支持的方法。", "使用 rpc.discover 查看支援的方法。"),
        "\n",
        language.select("Use ", "审核托管技能：", "檢閱受管理的技能："),
        "mercury-gateway gateway skills --help",
        language.select(" for managed skill reviews.", "", ""),
        "\n",
        language.select("Use ", "配置发行版：", "設定發行版："),
        "mercury-gateway profile --help",
        language.select(" for profile distributions.", "", ""),
        "\n",
        language.select("Use ", "批量导入会话：", "批次匯入會話："),
        "mercury-gateway import-sessions --help",
        language.select(" to copy local conversations.", "", ""),
        "\nmercury-gateway import-profile --help",
        "\n",
        language.select("Use ", "无界面 Telegram：", "無介面 Telegram："),
        "mercury-gateway gateway telegram --help",
        language.select(" for headless Telegram.", "", ""),
        "\n",
        language.select("Use ", "对外服务登录：", "對外服務登入："),
        "mercury-gateway gateway password --help",
        language.select(" for published sign-in.", "", ""),
        "\n",
        language.select(
            "Use mercury-gateway gateway status for private readiness and mercury-gateway gateway drain to settle work before restart. Ctrl-C or SIGTERM drains active work before shutdown.",
            "使用 mercury-gateway gateway status 检查本地就绪状态，使用 mercury-gateway gateway drain 在重启前完成在途任务。按 Ctrl-C 或发送 SIGTERM 后，网关会先尝试完成在途任务，再关闭。",
            "使用 mercury-gateway gateway status 檢查本機就緒狀態，使用 mercury-gateway gateway drain 在重新啟動前完成進行中的工作。按 Ctrl-C 或傳送 SIGTERM 後，閘道會先嘗試完成進行中的工作，再關閉。",
        ),
        "\n\n",
        language.select("Use ", "终端聊天：", "終端機聊天："),
        "mercury-gateway [gateway] chat --help",
        language.select(" for terminal chat.", "", ""),
        "\n",
        language.select("Use ", "网关管理：", "閘道管理："),
        "mercury-gateway [gateway] admin --help",
        language.select(" for owner administration.", "", ""),
        "\nmercury-gateway gateway run --supervised systemd|launchd --data-dir PATH\nmercury-gateway gateway service --help\nmercury-gateway gateway restart|restart-result --data-dir PATH --session ID",
    ].concat()
}

/// A one-word command that runs on its own, before the server reads its own flags.
#[derive(Clone, Copy)]
enum Module {
    Client,
    ImportSessions,
    ImportProfile,
    Password,
    Skills,
    Service,
    Profile,
    Telegram,
}

impl Module {
    fn parse(argument: &str) -> Option<Self> {
        match argument {
            "client" => Some(Self::Client),
            "import-sessions" => Some(Self::ImportSessions),
            "import-profile" => Some(Self::ImportProfile),
            "password" => Some(Self::Password),
            "skills" => Some(Self::Skills),
            "service" => Some(Self::Service),
            "profile" => Some(Self::Profile),
            "telegram" => Some(Self::Telegram),
            _ => None,
        }
    }

    async fn run(self, args: impl Iterator<Item = String>) -> Result<()> {
        match self {
            Self::Client => client::run(args).await,
            Self::ImportSessions => import_sessions::run(args),
            Self::ImportProfile => import_profile::run(args),
            Self::Password => password::run(args).await,
            Self::Skills => skills::run(args).await,
            Self::Service => service::run(args).await,
            Self::Profile => profile::run(args).await,
            Self::Telegram => telegram::run(args).await,
        }
    }
}

pub async fn serve(
    args: impl IntoIterator<Item = String>,
    configure_stock_plugins: impl FnOnce(&mut GatewayConfig),
) -> Result<()> {
    let mut port: Option<u16> = None;
    let mut host: Option<IpAddr> = None;
    let mut allow_remote = false;
    let mut tls_cert = None;
    let mut tls_key = None;
    let mut root = None;
    let mut ephemeral = false;
    let mut manager = None;
    let mut hosted_rooms = false;
    let mut bound_provider = false;
    let mut token_file = None;
    let mut args = args.into_iter().peekable();
    if let Some(command) = args.peek().and_then(|arg| operator::Command::parse(arg)) {
        args.next();
        return command.run(args).await;
    }
    if let Some(module) = args.peek().and_then(|argument| Module::parse(argument)) {
        args.next();
        return module.run(args).await;
    }
    if args.peek().is_some_and(|argument| argument == "host") {
        args.next();
        return serve_host(args, configure_stock_plugins).await;
    }
    if args.peek().is_some_and(|argument| matches!(argument.as_str(), "status" | "drain" | "restart" | "restart-result")) {
        let command = args.next().expect("matched a command");
        return control(&command, args).await;
    }
    if args.peek().is_some_and(|argument| argument == "run") { args.next(); }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ephemeral-token" => ephemeral = true,
            "--supervised" => {
                ensure!(manager.is_none(), "Specify --supervised only once");
                manager = Some(args.next().context("Provide a supervisor name")?);
            }
            "--hosted-rooms" => hosted_rooms = true,
            "--version" | "-V" => {
                println!("mercury-gateway {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--bound-provider-env" => bound_provider = true,
            "--port" => {
                port = Some(
                    args.next()
                        .context("--port requires a port number")?
                        .parse()
                        .context("Invalid port")?,
                )
            }
            "--host" => {
                host = Some(
                    args.next()
                        .context("--host requires an IP address")?
                        .parse()
                        .context("Invalid IP address")?,
                )
            }
            "--allow-remote" => allow_remote = true,
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(
                    args.next().context("--tls-cert requires a path")?,
                ))
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(
                    args.next().context("--tls-key requires a path")?,
                ))
            }
            "--data-dir" => {
                root = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ))
            }
            "--token-file" => {
                token_file = Some(PathBuf::from(
                    args.next().context("--token-file requires a path")?,
                ))
            }
            "--help" | "-h" => {
                println!("{}", help(Language::detect()));
                return Ok(());
            }
            _ => bail!("Unknown option: {arg}. Use --help"),
        }
    }
    let host = resolve_host(host, env_value("MERCURY_GATEWAY_HOST")?)?;
    let port = resolve_port(port, env_value("MERCURY_GATEWAY_PORT")?)?;
    let drain_timeout = parse_drain_timeout(env_value("MERCURY_DRAIN_TIMEOUT_SECS")?)?;
    ensure!(
        host.is_loopback() || allow_remote,
        "Only loopback gateway listeners are supported unless --allow-remote is present"
    );
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some(TlsConfig { cert, key }),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be used together"),
    };
    ensure!(
        host.is_loopback() || tls.is_some(),
        "Remote mode requires --tls-cert and --tls-key"
    );
    mercury_engine::environment::validate_provider()?;
    let root = match resolve_data_dir(root, env_value("MERCURY_DATA_DIR")?) {
        Some(root) => root,
        None => default_dir().await?,
    };
    fs::create_dir_all(&root).context("Could not create the data directory")?;
    let root = fs::canonicalize(&root)?;
    let supervisor = std::sync::Arc::new(super::Supervisor::new(manager.as_deref(), drain_timeout)?);
    let Some(lock) = super::try_profile_lock(&root)? else {
        return Ok(());
    };
    if discover(&root).await?.is_some() {
        return Ok(());
    }
    let profile = super::profile_id(&root)?;
    let replacement = restart::claim(&root, &profile, supervisor.name)?;
    let mut config = GatewayConfig::new(&root, Config::from_profile_env((!bound_provider).then_some(root.as_path())));
    config.hosted_rooms = hosted_rooms;
    configure_stock_plugins(&mut config);
    config.bind = (host, port).into();
    config.allow_remote = allow_remote;
    config.tls = tls;
    let token_path = configure_token(&mut config, &root, ephemeral, token_file)?;
    let control = transport::Listener::bind(&root)?;
    let name = mercury_library::profiles::name_for_home(&root);
    let gateway = Gateway::start_profile(config, profile, name.into(), lock).await?;
    if let Some(attempt) = replacement {
        attempt.finish(gateway.shared.readiness_snapshot().state == crate::readiness::State::Ready)?;
    }
    run_owner(gateway, &root, control, supervisor, token_path).await
}

fn configure_token(
    config: &mut GatewayConfig, root: &Path, ephemeral: bool, token_file: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    let token_path = if ephemeral {
        None
    } else if let Some(file) = token_file {
        config.token = read_or_create_token(&file)?;
        Some(file)
    } else if let Some(token) = mercury_engine::environment::nonempty("MERCURY_GATEWAY_SERVER_TOKEN")? {
        config.token = token;
        None
    } else {
        let file = root.join("gateway.token");
        config.token = read_or_create_token(&file)?;
        Some(file)
    };
    Ok(token_path)
}

async fn run_owner(
    gateway: crate::RunningGateway, root: &Path, control: transport::Listener,
    supervisor: std::sync::Arc<super::Supervisor>, token_path: Option<PathBuf>,
) -> Result<()> {
    let drain_timeout = supervisor.grace;
    println!(
        "{}",
        serde_json::json!({"implementation":"mercury","http_url":gateway.http_url(),"websocket_url":gateway.websocket_url(),"token_file":token_path,"protocol":"hermes-gateway-v1","scope":"documented subset"})
    );

    crate::status_report::start(&gateway.shared, root);
    let ctrl = tokio_util::sync::CancellationToken::new();
    let shared = gateway.shared.clone();
    let shutdown = shared.shutdown.clone();
    let drain_shared = shared.clone();
    let service = serve_managed(control, root, shared, ctrl.clone(), supervisor.clone());
    let cause = tokio::select! {
        result = service => result.map(|()| false),
        _ = ctrl.cancelled() => Ok(false),
        _ = shutdown.cancelled() => Ok(false),
        result = drain_on_signal(drain_shared.clone(), drain_timeout) => result,
    };
    // The drain clone must go before teardown: `shutdown` waits for the
    // last `Shared` clone to release the profile, and this frame's clone
    // would otherwise outlive the wait and fail every owner stop.
    drop(drain_shared);
    // Bound the teardown on every path: shutdown's tail can linger on a
    // stuck service or connection, and a supervisor (Docker, systemd)
    // must still see the process exit after the drain. Profile locks are
    // flock-based and release on exit. A timeout is logged, not hidden.
    // The normal bound sits above the inner worst case (four 5s phases:
    // scheduler, listener, services, profile release = 20s), so an
    // honest inner failure surfaces as this process's error instead of
    // being swallowed by an outer abort. Only the explicit impatient
    // paths (a second signal) may abandon teardown with success.
    let impatient = matches!(cause, Ok(true));
    let bound = if impatient {
        IMPATIENT_TEARDOWN_TIMEOUT
    } else {
        SERVE_TEARDOWN_TIMEOUT
    };
    // Total teardown is capped at `bound` from now. On the
    // non-impatient path this runs after any drain, so the
    // signal-to-exit worst case is the drain timeout plus this
    // teardown bound, not `bound` alone. The second-signal future is registered
    // and polled before the teardown await below; a second signal
    // during teardown tightens the wait to min(now + 2s, deadline)
    // instead of extending it.
    let deadline = std::time::Instant::now() + bound;
    let mut second = register_second_signal().await;
    let mut teardown = tokio::spawn(gateway.shutdown());
    let shutdown_result = tokio::select! {
        result = tokio::time::timeout(bound, &mut teardown) => {
            teardown_outcome(result, bound, &mut teardown, "Gateway shutdown task stopped unexpectedly", impatient)
        }
        signal = &mut second => {
            let _ = signal;
            let tighter = IMPATIENT_TEARDOWN_TIMEOUT
                .min(deadline.saturating_duration_since(std::time::Instant::now()));
            let result = tokio::time::timeout(tighter, &mut teardown).await;
            teardown_outcome(result, tighter, &mut teardown, "Gateway shutdown task stopped unexpectedly", true)
        }
    };
    // The initiating cause wins: a shutdown failure must not mask why the
    // serve loop actually ended.
    cause.and(shutdown_result)?;
    // Failure-only supervisors leave clean drains alone. Request a fresh
    // generation only after the outgoing owner has completed its teardown.
    ensure!(!supervisor.requested(), "Gateway drained for a supervised restart");
    let timings = mercury_engine::stage_timings::global();
    if let Some(line) = mercury_engine::stage_timings::summary_line(timings) {
        eprintln!("{line}");
    }
    Ok(())
}

/// Register the second-signal future and poll it once before teardown
/// starts, so its handlers are installed before any teardown await and
/// a registration failure is logged distinctly. A setup error degrades
/// to a pending future (teardown keeps its full bound) instead of
/// reading as an impatient second signal.
async fn register_second_signal(
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
    use futures_util::future::FutureExt;
    let mut signal = Box::pin(shutdown_signal());
    match signal.as_mut().now_or_never() {
        Some(Err(error)) => {
            eprintln!(
                "gateway could not register a second shutdown signal ({error:#}); \
                 continuing with the normal teardown bound"
            );
            Box::pin(std::future::pending())
        }
        _ => signal,
    }
}

fn control_help(command: &str) {
    let drain = command == "drain";
    let restart = matches!(command, "restart" | "restart-result");
    let options = if drain { " [--grace-seconds 0-60]" } else if restart { " --session ID" } else { "" };
    let title = if restart { "" } else if drain {
        Language::detect().select("", "等待当前任务完成后停止网关。\n", "等待目前工作完成後停止閘道。\n")
    } else {
        Language::detect().select("", "查看网关就绪状态。\n", "檢視閘道就緒狀態。\n")
    };
    println!("{title}mercury-gateway gateway {command} [--data-dir PATH]{options}");
}

async fn control(command: &str, mut args: impl Iterator<Item = String>) -> Result<()> {
    let restart = matches!(command, "restart" | "restart-result");
    let mut session = None;
    let drain = command == "drain";
    let mut root = None;
    let mut grace = crate::drain::DEFAULT_GRACE;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => root = Some(PathBuf::from(args.next().context("--data-dir requires a path")?)),
            "--session" if restart => {
                ensure!(session.is_none(), "Specify --session only once");
                session = Some(args.next().context("--session requires an ID")?);
            }
            "--grace-seconds" if drain => {
                let seconds = args.next().context("--grace-seconds requires a duration")?
                    .parse().context("Invalid grace period")?;
                grace = Duration::from_secs(seconds);
                crate::drain::validate_grace(grace)?;
            }
            "--help" | "-h" => {
                control_help(command);
                return Ok(());
            }
            _ => bail!("Unknown {command} option {arg}. Use --help"),
        }
    }
    let root = match resolve_data_dir(root, env_value("MERCURY_DATA_DIR")?) {
        Some(root) => root,
        None => existing_dir()?,
    };
    if restart {
        let session = session.filter(|id| !id.trim().is_empty()).context("Restart requires --session ID")?;
        return restart_command(command, &root, &session).await;
    }
    let owner = discover(&root).await?.context("No gateway owns this profile")?;
    if drain {
        owner.drain(grace).await?;
        println!("{}", Language::detect().select("Gateway stopped and released the profile", "网关已停止，配置已释放。", "閘道已停止，設定檔已釋出。"));
    } else {
        println!("{}", serde_json::to_string_pretty(&owner.readiness().await?)?);
    }
    Ok(())
}

async fn restart_command(command: &str, root: &Path, session: &str) -> Result<()> {
    if command == "restart-result" {
        return restart::deliver(root, &super::profile_id(root)?, session, |result| {
            let result = result.context("No settled restart for this session")?;
            let mut out = std::io::stdout().lock();
            writeln!(out, "{result}")?;
            out.flush()?;
            Ok(())
        });
    }
    let owner = discover(root).await?.context("No gateway owns this profile")?;
    ensure!(owner.is_native(), "Use the native profile owner for supervised restart");
    let mut params = owner.identity();
    params["session_id"] = serde_json::json!(session);
    println!("{}", owner.request("rust.restart", params).await?);
    Ok(())
}

fn install_host_plugins(config: &mut GatewayConfig, plugins: &GatewayConfig) {
    config.stock_adapters.clone_from(&plugins.stock_adapters);
    config.teams_plugin = plugins.teams_plugin.clone();
    config.optimization_plugin = plugins.optimization_plugin;
    config.plugin_tools.clone_from(&plugins.plugin_tools);
    config.peer_adapter = plugins.peer_adapter;
    config.document_plugin = plugins.document_plugin;
    config.image_plugin = plugins.image_plugin;
}

#[test]
fn hosted_profiles_inherit_only_the_configured_stock_plugins() {
    fn available() -> bool {
        true
    }
    fn render(
        _pdf: &std::path::Path,
        _dir: &std::path::Path,
        _first: u32,
        _last: u32,
        _timeout: std::time::Duration,
    ) -> Result<Vec<crate::stock_plugins::RenderedPage>, crate::stock_plugins::DocumentRenderError> {
        Ok(Vec::new())
    }
    let mut plugins = GatewayConfig::new("first", Config::default());
    plugins.optimization_plugin = Some(crate::OptimizationPlugin {
        refresh: |_, _, _, _| (0.0, 0.0, "fixture"),
        prepare_summary: |_, _| false,
    });
    plugins.peer_adapter = Some(|_, _| Ok(Default::default()));
    plugins.document_plugin = Some(crate::stock_plugins::DocumentPlugin {
        available,
        render,
    });
    fn image_request(_: &str, _: &str) -> serde_json::Value {
        serde_json::json!({})
    }
    fn image_read(_: &serde_json::Value) -> Result<crate::stock_plugins::ImagePluginOutput, String> {
        Err("fixture".into())
    }
    plugins.image_plugin = Some(crate::stock_plugins::ImageClient {
        request: image_request,
        read: image_read,
    });
    for home in ["first", "second"] {
        let mut profile = GatewayConfig::new(home, Config::default());
        assert!(profile.optimization_plugin.is_none());
        assert!(profile.document_plugin.is_none());
        assert!(profile.image_plugin.is_none());
        assert!(profile.peer_adapter.is_none());
        install_host_plugins(&mut profile, &plugins);
        assert!(profile.peer_adapter.is_some());
        assert_eq!((profile.optimization_plugin.unwrap().refresh)([0; 2], [0.0; 4], 0, 0).2, "fixture");
        assert!(profile.document_plugin.is_some_and(|plugin| (plugin.available)()));
        assert!(profile.image_plugin.is_some());
        let bare = GatewayConfig::new(home, Config::default());
        install_host_plugins(&mut profile, &bare);
        assert!(profile.peer_adapter.is_none());
        assert!(profile.optimization_plugin.is_none());
        assert!(profile.document_plugin.is_none());
        assert!(profile.image_plugin.is_none());
    }
}

async fn serve_host(
    mut args: impl Iterator<Item = String>,
    configure_stock_plugins: impl FnOnce(&mut GatewayConfig),
) -> Result<()> {
    use serde_json::json;

    let mut port: Option<u16> = None;
    let mut host: Option<IpAddr> = None;
    let mut homes = Vec::new();
    let mut hosted_rooms = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                host = Some(args.next().context("--host requires an address")?.parse()?);
            }
            "--port" => {
                port = Some(args.next().context("--port requires a number")?.parse()?);
            }
            "--profile" => homes.push(PathBuf::from(
                args.next().context("--profile requires a profile home")?,
            )),
            "--hosted-rooms" => hosted_rooms = true,
            "--help" | "-h" => {
                let title = Language::detect().select("", "托管一个或多个配置。\n", "託管一或多個設定檔。\n");
                println!("{title}mercury-gateway gateway host [--host 127.0.0.1] [--port 8765] [--hosted-rooms] --profile PATH [--profile PATH ...]");
                return Ok(());
            }
            _ => bail!("Unknown host option {arg}. Use --help"),
        }
    }
    let host = resolve_host(host, env_value("MERCURY_GATEWAY_HOST")?)?;
    let port = resolve_port(port, env_value("MERCURY_GATEWAY_PORT")?)?;
    ensure!(!homes.is_empty(), "Supply at least one --profile home");
    let gateway = GatewayHost::bind((host, port).into()).await?;
    mercury_engine::environment::validate_provider()?;
    // This template carries plugin registrations only. No default profile
    // should supply a credential to a mounted profile.
    let mut plugins = GatewayConfig::new(&homes[0], Config::default());
    configure_stock_plugins(&mut plugins);
    let mut profiles = Vec::new();
    let mut served = 0;
    for home in homes {
        let mut config = GatewayConfig::for_profile(&home);
        config.hosted_rooms = hosted_rooms;
        install_host_plugins(&mut config, &plugins);
        profiles.push(match gateway.start_profile(config).await {
            Ok(owner) => {
                served += 1;
                json!({"home":home,"state":"ready","api_base_url":owner.api_base_url(),
                    "instance_id":owner.instance_id()})
            }
            Err(error) => json!({"home":home,"state":"error","message":error.to_string()}),
        });
    }
    println!("{}", json!({"implementation":"mercury","http_url":format!("http://{}", gateway.address()),"profiles":profiles}));
    if served == 0 {
        shutdown_host(gateway).await?;
        bail!("Could not start any requested profile");
    }
    let signal = shutdown_signal().await;
    // The hosted listener stops immediately on signal (no drain), but the
    // teardown is still bounded like `serve`: thirty-five seconds
    // normally, and a second signal abandons it after two seconds. The
    // signal cause wins over a teardown failure, mirroring `serve`.
    signal.and(shutdown_host(gateway).await)
}

/// Normal outer teardown bound for `serve`. Above the single-profile
/// inner worst case (scheduler 5s + listener 5s + services 5s +
/// profile release 5s = 20s) so the cap only fires when teardown is
/// genuinely stuck beyond every inner bound.
const SERVE_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(25);
/// Normal outer teardown bound for the hosted listener. Above the
/// hosted inner worst case (25s collective profile bound + 5s
/// listener phase = 30s), for the same reason as `serve`.
const HOST_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(35);
/// Teardown bound after an explicit second signal: the operator asked
/// to stop now, so abandoning the teardown may still report success.
const IMPATIENT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound hosted teardown the way `serve` bounds its own. Total
/// teardown is capped at thirty-five seconds from the first signal
/// (this function's entry): the second-signal future is registered
/// and polled before the teardown await, a second signal during
/// teardown tightens the wait to min(now + 2s, deadline) and may
/// abandon the teardown with success, and any other timeout is an
/// error so a stuck host exits nonzero instead of falsely succeeding.
async fn shutdown_host(gateway: GatewayHost) -> Result<()> {
    let deadline = std::time::Instant::now() + HOST_TEARDOWN_TIMEOUT;
    let mut second = register_second_signal().await;
    let mut teardown = tokio::spawn(gateway.shutdown());
    tokio::select! {
        result = tokio::time::timeout(HOST_TEARDOWN_TIMEOUT, &mut teardown) => {
            return host_teardown_outcome(result, HOST_TEARDOWN_TIMEOUT, &mut teardown, false);
        }
        signal = &mut second => {
            let _ = signal;
        }
    }
    let tighter = IMPATIENT_TEARDOWN_TIMEOUT
        .min(deadline.saturating_duration_since(std::time::Instant::now()));
    await_host_teardown(&mut teardown, tighter).await
}

async fn await_host_teardown(
    teardown: &mut tokio::task::JoinHandle<Result<()>>,
    bound: Duration,
) -> Result<()> {
    let result = tokio::time::timeout(bound, &mut *teardown).await;
    host_teardown_outcome(result, bound, teardown, true)
}

fn host_teardown_outcome(
    result: std::result::Result<
        std::result::Result<Result<()>, tokio::task::JoinError>,
        tokio::time::error::Elapsed,
    >,
    bound: Duration,
    teardown: &mut tokio::task::JoinHandle<Result<()>>,
    impatient: bool,
) -> Result<()> {
    teardown_outcome(
        result,
        bound,
        teardown,
        "Gateway host shutdown task stopped unexpectedly",
        impatient,
    )
}

/// Map a bounded teardown await to its result. A task that finished
/// as the deadline expired keeps its real result instead of a timeout.
/// A genuine timeout aborts the task and is an error, so the process
/// exits nonzero rather than reporting success for unfinished
/// teardown — except on the impatient second-signal path
/// (`impatient`), where the operator explicitly forced abandonment.
fn teardown_outcome(
    result: std::result::Result<
        std::result::Result<Result<()>, tokio::task::JoinError>,
        tokio::time::error::Elapsed,
    >,
    bound: Duration,
    teardown: &mut tokio::task::JoinHandle<Result<()>>,
    context: &str,
    impatient: bool,
) -> Result<()> {
    match result {
        Ok(joined) => joined.context(context.to_owned()).and_then(|result| result),
        Err(_) => {
            use futures_util::future::FutureExt;
            if let Some(joined) = (&mut *teardown).now_or_never() {
                return joined.context(context.to_owned()).and_then(|result| result);
            }
            teardown.abort();
            eprintln!("gateway shutdown did not finish within {bound:?}; exiting anyway");
            if impatient {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "gateway shutdown did not finish within {bound:?}"
                ))
            }
        }
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { signal = tokio::signal::ctrl_c() => signal?, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

const DEFAULT_GATEWAY_HOST: &str = "127.0.0.1";
const DEFAULT_GATEWAY_PORT: u16 = 8765;

/// Read an env var, treating unset, empty, and whitespace-only values as
/// unset. A non-UTF8 value is a startup error naming the variable, never a
/// silent unset.
fn env_value(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => Ok(None),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} is not valid UTF-8")
        }
    }
}

fn resolve_host(cli: Option<IpAddr>, env: Option<String>) -> Result<IpAddr> {
    // An invalid env value refuses startup even when a flag overrides it:
    // silently ignoring a misconfigured variable hides operator mistakes.
    let env_host = env
        .map(|value| {
            value.trim().parse().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid MERCURY_GATEWAY_HOST '{value}': expected an IP address"
                )
            })
        })
        .transpose()?;
    if let Some(host) = cli {
        return Ok(host);
    }
    match env_host {
        Some(host) => Ok(host),
        None => Ok(DEFAULT_GATEWAY_HOST.parse()?),
    }
}

fn resolve_port(cli: Option<u16>, env: Option<String>) -> Result<u16> {
    let env_port = env
        .map(|value| {
            value.trim().parse().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid MERCURY_GATEWAY_PORT '{value}': expected a port number 0-65535"
                )
            })
        })
        .transpose()?;
    if let Some(port) = cli {
        return Ok(port);
    }
    match env_port {
        Some(port) => Ok(port),
        None => Ok(DEFAULT_GATEWAY_PORT),
    }
}

fn resolve_data_dir(cli: Option<PathBuf>, env: Option<String>) -> Option<PathBuf> {
    cli.or_else(|| env.map(|value| PathBuf::from(value.trim())))
}

fn parse_drain_timeout(env: Option<String>) -> Result<Duration> {
    let Some(value) = env else {
        return Ok(crate::drain::DEFAULT_GRACE);
    };
    let seconds: u64 = value.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid MERCURY_DRAIN_TIMEOUT_SECS '{value}': expected whole seconds 0-60"
        )
    })?;
    let grace = Duration::from_secs(seconds);
    crate::drain::validate_grace(grace).map_err(|error| {
        anyhow::anyhow!("Invalid MERCURY_DRAIN_TIMEOUT_SECS '{value}': {error}")
    })?;
    Ok(grace)
}

/// Drain in-flight work on the first signal. A second signal during the
/// grace window returns `true` ("impatient"): the operator asked to stop
/// now, so the caller bounds the remaining teardown instead of waiting
/// on it indefinitely.
async fn drain_on_signal(
    shared: std::sync::Arc<crate::Shared>,
    grace: Duration,
) -> Result<bool> {
    shutdown_signal().await?;
    // start_drain fences new work and cancels `shutdown` once admitted work
    // settles or the grace deadline passes. A repeat call (or one racing an
    // existing shutdown) just reports the standing deadline or errors, and
    // waiting on `shutdown` below is correct either way.
    let _ = shared.start_drain(grace);
    tokio::select! {
        _ = shared.shutdown.cancelled() => Ok(false),
        result = shutdown_signal() => result.map(|()| true),
    }
}

fn read_or_create_token(path: &Path) -> Result<String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "Token file must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o077 == 0,
                    "Token file permissions must be private (chmod 600 {})",
                    path.display()
                );
            }
            let token = fs::read_to_string(path).context("Could not read gateway token")?;
            ensure!(
                !token.trim().is_empty(),
                "Gateway token file must not be empty"
            );
            Ok(token.trim().into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            let token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(path)
                .context("Could not create private gateway token file")?;
            writeln!(file, "{token}")?;
            file.sync_all()?;
            Ok(token)
        }
        Err(error) => Err(error).context("Could not inspect token file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some_env(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    #[test]
    fn port_cli_wins_over_env() {
        assert_eq!(resolve_port(Some(1234), some_env("9999")).unwrap(), 1234);
    }

    #[test]
    fn port_env_used_without_cli() {
        assert_eq!(resolve_port(None, some_env("9999")).unwrap(), 9999);
        assert_eq!(resolve_port(None, some_env("0")).unwrap(), 0);
    }

    #[test]
    fn port_defaults_to_8765() {
        assert_eq!(resolve_port(None, None).unwrap(), 8765);
    }

    #[test]
    fn port_invalid_env_refuses_startup() {
        for value in ["abc", "65536", "-1", "80.5"] {
            let error = resolve_port(None, some_env(value)).unwrap_err();
            assert!(
                error.to_string().contains("MERCURY_GATEWAY_PORT"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn invalid_env_refuses_even_with_cli_flag() {
        assert!(resolve_port(Some(1234), some_env("abc")).is_err());
        assert!(
            resolve_host(Some("127.0.0.1".parse().unwrap()), some_env("localhost")).is_err()
        );
    }

    #[test]
    fn host_cli_wins_over_env() {
        let cli: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(resolve_host(Some(cli), some_env("0.0.0.0")).unwrap(), cli);
    }

    #[test]
    fn host_env_used_without_cli() {
        let expected: IpAddr = "0.0.0.0".parse().unwrap();
        assert_eq!(resolve_host(None, some_env("0.0.0.0")).unwrap(), expected);
    }

    #[test]
    fn host_defaults_to_loopback() {
        let expected: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(resolve_host(None, None).unwrap(), expected);
    }

    #[test]
    fn host_invalid_env_refuses_startup() {
        for value in ["localhost", "999.0.0.1", "127.0.0.1:8000"] {
            let error = resolve_host(None, some_env(value)).unwrap_err();
            assert!(
                error.to_string().contains("MERCURY_GATEWAY_HOST"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn data_dir_cli_wins_over_env() {
        let cli = resolve_data_dir(Some(PathBuf::from("/cli")), some_env("/env"));
        assert_eq!(cli, Some(PathBuf::from("/cli")));
    }

    #[test]
    fn data_dir_env_used_without_cli() {
        assert_eq!(
            resolve_data_dir(None, some_env("/env")),
            Some(PathBuf::from("/env"))
        );
        assert_eq!(resolve_data_dir(None, None), None);
    }

    #[test]
    fn drain_timeout_defaults_to_15_seconds() {
        assert_eq!(parse_drain_timeout(None).unwrap(), Duration::from_secs(15));
    }

    #[test]
    fn drain_timeout_parses_env_seconds() {
        assert_eq!(
            parse_drain_timeout(some_env("10")).unwrap(),
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_drain_timeout(some_env("0")).unwrap(),
            Duration::from_secs(0)
        );
        assert_eq!(
            parse_drain_timeout(some_env(" 60 ")).unwrap(),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn drain_timeout_invalid_env_refuses_startup() {
        for value in ["abc", "-5", "61", "99999999999999999999999"] {
            let error = parse_drain_timeout(some_env(value)).unwrap_err();
            assert!(
                error.to_string().contains("MERCURY_DRAIN_TIMEOUT_SECS"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn chinese_help_preserves_command_syntax_and_protocol_names() {
        for (language, gateway, client, chat, session) in [
            (Language::English, "Mercury gateway", "gateway client", "Target: ", "Inspect one session"),
            (Language::Simplified, "Mercury 网关", "网关客户端", "目标：", "查看会话"),
            (Language::Traditional, "Mercury 閘道", "閘道用戶端", "目標：", "檢視工作階段"),
        ] {
            for (page, prose, syntax) in [
                (help(language), gateway, "mercury-gateway [--host 127.0.0.1]"),
                (client::help(language), client, "--params JSON"),
                (chat::help(language), chat, "--session ID --respond PROMPT_ID --generation N --choice once|deny"),
                (admin::help(language), session, "sessions get --params JSON"),
            ] {
                assert!(page.contains(prose), "{language:?}: {prose}");
                assert!(page.contains(syntax), "{language:?}: {syntax}");
            }
            assert!(help(language).contains("rpc.discover"));
            assert!(chat::help(language).contains("replay_epoch"));
            assert!(admin::help(language).contains("session_id"));
        }
    }

    #[test]
    fn help_says_a_stop_signal_drains_work_in_every_language() {
        for (language, sentence) in [
            (Language::English, "Ctrl-C or SIGTERM drains active work before shutdown."),
            (Language::Simplified, "按 Ctrl-C 或发送 SIGTERM 后，网关会先尝试完成在途任务，再关闭。"),
            (Language::Traditional, "按 Ctrl-C 或傳送 SIGTERM 後，閘道會先嘗試完成進行中的工作，再關閉。"),
        ] {
            assert!(help(language).contains(sentence), "{language:?}: {sentence}");
        }
    }

    #[tokio::test]
    async fn teardown_outcome_propagates_the_inner_error() {
        let mut task = tokio::spawn(async { anyhow::bail!("inner boom") });
        let joined = (&mut task).await;
        let error = teardown_outcome(
            Ok(joined),
            Duration::from_secs(5),
            &mut task,
            "test teardown",
            false,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("inner boom"), "{error:#}");
    }

    #[tokio::test]
    async fn teardown_timeout_is_an_error_unless_impatient() {
        let bound = Duration::from_millis(10);
        let mut stuck = tokio::spawn(std::future::pending::<Result<()>>());
        let timed_out = tokio::time::timeout(bound, &mut stuck).await;
        let error = teardown_outcome(
            timed_out,
            bound,
            &mut stuck,
            "test teardown",
            false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("did not finish within"),
            "{error}"
        );

        let mut stuck = tokio::spawn(std::future::pending::<Result<()>>());
        let timed_out = tokio::time::timeout(bound, &mut stuck).await;
        teardown_outcome(timed_out, bound, &mut stuck, "test teardown", true).unwrap();
    }
}
