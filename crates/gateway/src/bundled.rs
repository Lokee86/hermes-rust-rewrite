//! The gateway executable and native clients bundle the stock plugins.

pub use mercury_gateway_core::{
    GatewayConfig, HostedRoomLease, METHODS, PeerIdentity, RunningGateway, SessionGrant,
    SessionOperation, SessionRoute, TlsConfig, client, messaging, replay, stock_plugins,
};
use std::{net::SocketAddr, path::Path, process::ExitCode};

pub use mercury_gateway_core::capture_report_environment;

/// Signal helpers. Only the `signal` feature registers profile methods.
#[cfg(feature = "signal-delivery")]
pub use mercury_signal_plugin as signal_delivery;

/// Install native providers before reading the first saved route or validating environment.
pub fn register_model_providers() -> anyhow::Result<()> {
    mercury_claude_api_plugin::register()
}

pub struct Gateway;

const STOCK_MESSENGERS: &[messaging::StockAdapter] = &[
    mercury_discord_plugin::STOCK_ADAPTER,
    mercury_telegram_plugin::STOCK_ADAPTER,
    mercury_slack_plugin::STOCK_ADAPTER,
    mercury_whatsapp_plugin::LINKED_ADAPTER,
    mercury_whatsapp_plugin::CLOUD_ADAPTER,
    #[cfg(feature = "relay")]
    mercury_relay_plugin::STOCK_ADAPTER,
    #[cfg(feature = "signal")]
    mercury_signal_plugin::STOCK_ADAPTER,
    #[cfg(feature = "feishu")]
    mercury_feishu_plugin::STOCK_ADAPTER,
    #[cfg(feature = "qqbot")]
    mercury_qqbot_plugin::STOCK_ADAPTER,
    #[cfg(feature = "ntfy")]
    mercury_ntfy_plugin::STOCK_ADAPTER,
];

fn configure_optional_plugins(config: &mut GatewayConfig) {
    #[cfg(feature = "a2a")]
    {
        config.peer_adapter = Some(mercury_a2a_plugin::load);
    }
    #[cfg(feature = "optimization")]
    {
        config.optimization_plugin = Some(mercury_gateway_core::OptimizationPlugin {
            refresh: mercury_optimization_plugin::refresh,
            prepare_summary: mercury_optimization_plugin::prepare_summary,
        });
    }
    #[cfg(feature = "computer-use")]
    config.plugin_tools.push(std::sync::Arc::new(mercury_computer_use_plugin::ComputerUse));
    #[cfg(feature = "browser")]
    config.plugin_tools.push(std::sync::Arc::new(mercury_computer_use_plugin::Browser));
    #[cfg(feature = "image-generation")]
    {
        fn read_image(
            reply: &serde_json::Value,
        ) -> Result<mercury_gateway_core::stock_plugins::ImagePluginOutput, String> {
            mercury_image_plugin::image(reply).map(|image| match image {
                mercury_image_plugin::Image::Inline(bytes) => {
                    mercury_gateway_core::stock_plugins::ImagePluginOutput::Inline(bytes)
                }
                mercury_image_plugin::Image::Link(link) => {
                    mercury_gateway_core::stock_plugins::ImagePluginOutput::Link(link)
                }
            })
        }
        config.image_plugin = Some(mercury_gateway_core::stock_plugins::ImageClient {
            request: mercury_image_plugin::request,
            read: read_image,
        });
    }
    #[cfg(not(any(feature = "optimization", feature = "a2a", feature = "image-generation", feature = "computer-use", feature = "browser")))]
    let _ = config;
}

#[cfg(feature = "document")]
fn render_document(
    pdf: &Path,
    dir: &Path,
    first_page: u32,
    last_page: u32,
    timeout: std::time::Duration,
) -> Result<
    Vec<mercury_gateway_core::stock_plugins::RenderedPage>,
    mercury_gateway_core::stock_plugins::DocumentRenderError,
> {
    mercury_pdf_plugin::render(pdf, dir, first_page, last_page, timeout)
        .map(|pages| {
            pages
                .into_iter()
                .map(|page| mercury_gateway_core::stock_plugins::RenderedPage {
                    page: page.page,
                    path: page.path,
                })
                .collect()
        })
        .map_err(
            |error| mercury_gateway_core::stock_plugins::DocumentRenderError {
                message: error.message,
            },
        )
}

fn configure_document(config: &mut GatewayConfig) {
    #[cfg(feature = "document")]
    {
        config.document_plugin = Some(mercury_gateway_core::stock_plugins::DocumentPlugin {
            available: mercury_pdf_plugin::available,
            render: render_document,
        });
    }
    #[cfg(not(feature = "document"))]
    let _ = config;
}

fn configure_stock_plugins(config: &mut GatewayConfig) {
    configure_optional_plugins(config);
    configure_document(config);
    #[cfg(feature = "handoff")]
    {
        config.messaging_plugin = Some(mercury_handoff_plugin::PLUGIN);
    }
    #[cfg(feature = "prompt-history")]
    {
        use mercury_local_prompt_history_plugin as history;
        config.prompt_history = Some(stock_plugins::PromptHistoryPlugin {
            consent: history::consent,
            list: history::list_for,
            add: history::add_for,
        });
    }
    config.stock_adapters.extend_from_slice(STOCK_MESSENGERS);
    config.worker_plugin = Some(mercury_kanban_plugin::PLUGIN);
    config.teams_plugin = Some(stock_plugins::TeamsPlugin {
        load: mercury_teams_plugin::load,
        initialize: mercury_teams_plugin::initialize,
    });
}

#[cfg(feature = "document")]
#[test]
fn stock_document_plugin_errors_when_the_renderer_cannot_render() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.pdf");
    assert!(
        render_document(
            &missing,
            dir.path(),
            1,
            1,
            std::time::Duration::from_secs(5),
        )
        .is_err()
    );
}

#[test]
fn bundled_provider_registration_exposes_the_paid_claude_adapter() {
    register_model_providers().unwrap();
    let id = mercury_engine::model_provider::PluginId::lookup("claude-api").unwrap();
    assert_eq!(id.provider().base_url, mercury_engine::ANTHROPIC);
}

#[test]
fn stock_gateway_installs_the_optimization_policy_only_when_bundled() {
    let mut config = GatewayConfig::new("fixture", Default::default());
    assert!(config.plugin_tools.is_empty());
    assert!(config.optimization_plugin.is_none());
    assert!(config.document_plugin.is_none());
    assert!(config.image_plugin.is_none());
    assert!(config.prompt_history.is_none());
    assert!(config.messaging_plugin.is_none());
    assert!(config.peer_adapter.is_none());
    assert!(config.teams_plugin.is_none());
    configure_stock_plugins(&mut config);
    assert_eq!(
        config.optimization_plugin.is_some(),
        cfg!(feature = "optimization")
    );
    assert_eq!(config.plugin_tools.iter().any(|tool| tool.name() == "computer_use"), cfg!(feature = "computer-use"));
    assert_eq!(config.plugin_tools.iter().any(|tool| tool.name() == "browser"), cfg!(feature = "browser"));
    assert_eq!(config.document_plugin.is_some(), cfg!(feature = "document"));
    assert_eq!(config.image_plugin.is_some(), cfg!(feature = "image-generation"));
    assert_eq!(config.prompt_history.is_some(), cfg!(feature = "prompt-history"));
    assert_eq!(config.messaging_plugin.is_some(), cfg!(feature = "handoff"));
    assert_eq!(config.peer_adapter.is_some(), cfg!(feature = "a2a"));
    assert!(config.teams_plugin.is_some());
    assert_eq!(config.stock_adapters.len(), STOCK_MESSENGERS.len());
}

impl Gateway {
    pub async fn start(mut config: GatewayConfig) -> anyhow::Result<RunningGateway> {
        register_model_providers()?;
        configure_stock_plugins(&mut config);
        mercury_gateway_core::Gateway::start(config).await
    }
}

/// A shared listener with the bundled stock messaging adapters available to each profile.
pub struct GatewayHost(mercury_gateway_core::GatewayHost);

impl GatewayHost {
    pub async fn bind(bind: SocketAddr) -> anyhow::Result<Self> {
        register_model_providers()?;
        Ok(Self(mercury_gateway_core::GatewayHost::bind(bind).await?))
    }

    pub fn address(&self) -> SocketAddr {
        self.0.address()
    }

    pub async fn start_profile(
        &self,
        mut config: GatewayConfig,
    ) -> anyhow::Result<owner::OwnerConnection> {
        configure_stock_plugins(&mut config);
        self.0.start_profile(config).await
    }

    pub async fn stop_profile(&self, home: &Path) -> anyhow::Result<bool> {
        self.0.stop_profile(home).await
    }

    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.0.shutdown().await
    }
}

pub mod owner {
    pub use mercury_gateway_core::owner::{
        OwnerConnection, ScopedSessionTicket, default_dir, discover, dispatch_role,
        ensure_configured, ensure_local, profile_id,
    };

    #[cfg(any(feature = "openai-server", test))]
    fn take_openai_server(args: &mut std::iter::Peekable<impl Iterator<Item = String>>) -> anyhow::Result<bool> {
        if args.next_if_eq("--openai-server").is_none() {
            return Ok(false);
        }
        anyhow::ensure!(args.peek().is_none_or(|arg| arg.starts_with('-')), "Use a single profile listener");
        Ok(true)
    }

    #[test]
    fn openai_server_selects_only_a_single_profile_and_preserves_listener_options() {
        let mut plain = ["--port", "0"].map(str::to_owned).into_iter().peekable();
        assert!(!take_openai_server(&mut plain).unwrap());
        assert_eq!(plain.collect::<Vec<_>>(), ["--port", "0"]);

        let mut selected = ["--openai-server", "--port", "0"].map(str::to_owned).into_iter().peekable();
        assert!(take_openai_server(&mut selected).unwrap());
        assert_eq!(selected.collect::<Vec<_>>(), ["--port", "0"]);

        let mut host = ["--openai-server", "host"].map(str::to_owned).into_iter().peekable();
        assert_eq!(take_openai_server(&mut host).unwrap_err().to_string(), "Use a single profile listener");
    }

    #[cfg(feature = "openai-server")]
    #[tokio::test]
    async fn openai_server_routes_the_version_flag_without_opening_a_listener() {
        serve(["--openai-server", "--version"].map(str::to_owned)).await.unwrap();
    }

    pub async fn serve(args: impl IntoIterator<Item = String>) -> anyhow::Result<()> {
        super::register_model_providers()?;
        #[cfg(feature = "openai-server")]
        let mut args = args.into_iter().peekable();
        #[cfg(feature = "openai-server")]
        if take_openai_server(&mut args)? {
            return mercury_gateway_core::owner::serve(args, |config| {
                super::configure_stock_plugins(config);
                config.inbound_adapter = Some(mercury_openai_plugin::adapter());
            }).await;
        }
        #[cfg(feature = "timeline")]
        let args = {
            let args: Vec<_> = args.into_iter().collect();
            if super::timeline::handle(&args, |line| println!("{line}")).await? {
                return Ok(());
            }
            args
        };
        mercury_gateway_core::owner::serve(args, super::configure_stock_plugins).await
    }

    /// Write an operator failure to stderr, leaving other errors to the launcher.
    pub fn report_operator_error(error: &anyhow::Error) -> bool {
        let Some(report) = mercury_gateway_core::owner::operator_error_json(error) else {
            return false;
        };
        eprintln!("{report}");
        true
    }
}

/// Run a packaged gateway, reporting operator failures as JSON on stderr.
pub fn run() -> anyhow::Result<ExitCode> {
    register_model_providers()?;
    if let Some(code) = owner::dispatch_role() {
        std::process::exit(code);
    }
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "gateway") {
        args.next();
    }
    match tokio::runtime::Runtime::new()?.block_on(owner::serve(args)) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) if owner::report_operator_error(&error) => Ok(ExitCode::FAILURE),
        Err(error) => Err(error),
    }
}

#[cfg(any(feature = "timeline", test))]
mod timeline {
    //! Explicit local CLI view. Both note pages and the skill graph come from
    //! the same private owner connection. No remote or bot overrides are accepted.
    use crate::client::GatewayClient;
    use anyhow::{Context, Result, bail, ensure};
    use mercury_gateway_core::owner::connect_skill_client;
    use mercury_timeline_plugin::{Notes, Skills, timeline};
    use serde_json::{Map, Value, json};
    use std::path::PathBuf;

    pub(super) async fn handle(args: &[String], mut output: impl FnMut(String)) -> Result<bool> {
        let Some((group, rest)) = args.split_first() else {
            return Ok(false);
        };
        if group != "skills" {
            return Ok(false);
        }
        match rest.split_first() {
            Some((verb, args)) if verb == "timeline" => {
                output(run(args.iter().cloned()).await?);
                return Ok(true);
            }
            Some((verb, _)) if is_help(verb) => output(help()),
            None => output(help()),
            _ => {}
        }
        Ok(false)
    }

    fn is_help(arg: &str) -> bool {
        matches!(arg, "--help" | "-h")
    }

    fn help() -> String {
        let summary = mercury_engine::language::Language::detect().select(
            "Show a read-only page of skill history and current notes",
            "只读查看技能历史和当前笔记",
            "唯讀檢視技能歷程與目前的筆記",
        );
        format!(
            "mercury-gateway gateway skills timeline [--data-dir PATH] [--limit N] [--offset N] [--history-offset N] [--history-limit N] [--memory-offset N] [--user-offset N]\n  {summary}"
        )
    }

    #[derive(Default)]
    struct Options {
        root: Option<PathBuf>,
        numbers: Map<String, Value>,
    }

    impl Options {
        fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
            let mut options = Self::default();
            while let Some(key) = args.next() {
                let value = args
                    .next()
                    .with_context(|| format!("{key} needs a value"))?;
                match key.as_str() {
                    "--data-dir" => {
                        ensure!(
                            options.root.replace(value.into()).is_none(),
                            "Duplicate --data-dir"
                        );
                    }
                    "--limit" | "--offset" | "--history-offset" | "--history-limit"
                    | "--memory-offset" | "--user-offset" => {
                        let n: usize = value
                            .parse()
                            .with_context(|| format!("Invalid value for {key}"))?;
                        if key.ends_with("limit") {
                            ensure!((1..=100).contains(&n), "Use a limit of 1 to 100");
                        }
                        let name = key[2..].replace('-', "_");
                        ensure!(
                            options.numbers.insert(name, json!(n)).is_none(),
                            "Duplicate {key}"
                        );
                    }
                    _ => bail!("Unknown timeline option. Use --help"),
                }
            }
            Ok(options)
        }

        fn requests(mut self) -> [Value; 3] {
            let mut notes = |target: &str| {
                let offset = self
                    .numbers
                    .remove(&format!("{target}_offset"))
                    .unwrap_or(json!(0));
                let limit = self.numbers.get("limit").cloned().unwrap_or(json!(25));
                json!({"action":"list","target":target,"offset":offset,"limit":limit})
            };
            let memory = notes("memory");
            let user = notes("user");
            [memory, user, Value::Object(self.numbers)]
        }
    }

    async fn fetch(client: &GatewayClient, [memory, user, graph]: [Value; 3]) -> Result<Value> {
        let skills: Skills =
            serde_json::from_value(client.request("skill.learning.graph", graph).await?)?;
        let memory: Notes = serde_json::from_value(client.request("memory.notes", memory).await?)?;
        let user: Notes = serde_json::from_value(client.request("memory.notes", user).await?)?;
        Ok(timeline(skills, [memory, user]))
    }

    async fn run(args: impl Iterator<Item = String>) -> Result<String> {
        let mut args = args.peekable();
        if args.peek().is_some_and(|value| is_help(value)) {
            return Ok(help());
        }
        let mut options = Options::parse(args)?;
        let client = connect_skill_client(options.root.take()).await?;
        let result = fetch(&client, options.requests()).await;
        client.close();
        Ok(serde_json::to_string_pretty(&result?)?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn only_timeline_owns_its_help_and_errors() -> Result<()> {
            for (args, handled, shows_help) in [
                ("", false, false),
                ("admin timeline", false, false),
                ("skills", false, true),
                ("skills --help", false, true),
                ("skills graph", false, false),
                ("skills timeline -h", true, true),
            ] {
                let mut lines = Vec::new();
                let words: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
                assert_eq!(
                    handle(&words, |line| lines.push(line)).await?,
                    handled,
                    "{args}"
                );
                if shows_help {
                    assert_eq!(lines.len(), 1, "{args}");
                    assert!(lines[0].contains("skills timeline [--data-dir PATH]"));
                } else {
                    assert!(lines.is_empty(), "{args}");
                }
            }
            let bad = ["skills", "timeline", "--bot", "remote"].map(str::to_owned);
            assert!(handle(&bad, |_| panic!("unexpected output")).await.is_err());
            Ok(())
        }

        #[tokio::test]
        async fn a_disconnected_owner_cannot_be_reported_as_an_empty_timeline() {
            let options = Options::default();
            let error = fetch(&GatewayClient::default(), options.requests())
                .await
                .unwrap_err();
            assert!(matches!(
                error.downcast_ref::<crate::client::ClientError>(),
                Some(crate::client::ClientError::NotConnected)
            ));
        }

        #[test]
        fn offsets_apply_only_to_their_own_sources() {
            let parse = |args: &str| Options::parse(args.split_whitespace().map(str::to_owned));
            let mut options = parse("--data-dir /profile --limit 20 --offset 3 --user-offset 7 --memory-offset 9 --history-limit 4 --history-offset 2").unwrap();
            assert_eq!(options.root.take(), Some(PathBuf::from("/profile")));
            assert_eq!(
                options.requests(),
                [
                    json!({"action":"list","target":"memory","offset":9,"limit":20}),
                    json!({"action":"list","target":"user","offset":7,"limit":20}),
                    json!({"offset":3,"limit":20,"history_offset":2,"history_limit":4}),
                ]
            );
            assert_eq!(
                parse("").unwrap().requests()[0],
                json!({"action":"list","target":"memory","offset":0,"limit":25})
            );
            for args in [
                "--bot other",
                "--offset -1",
                "--limit 101",
                "--offset 1 --offset 2",
                "--history-limit 0",
                "--data-dir a --data-dir b",
                "--user-offset",
            ] {
                assert!(parse(args).is_err(), "{args}");
            }
        }
    }
}
