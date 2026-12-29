//! Optional QQ Bot adapter for the native profile gateway.
mod api;
mod delivery;
mod socket;

#[cfg(test)]
mod tests;

use api::Api;
pub use api::ApiError;
use mercury_engine::plugins;
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, PromptText, Room, SendAttempt, StockAdapter,
    StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use mercury_library::MessagingPackageStatus;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::IpAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "qqbot";
const MAX_TEXT: usize = 2_000;
const PROMPT_TEXT: PromptText = PromptText {
    limit: MAX_TEXT,
    escaped: false,
};

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[socket::TABLE],
    configure,
    replace_credential,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub app_id: String,
    #[serde(default)]
    pub api_origin: Option<String>,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
    #[serde(default)]
    pub intents: Option<u64>,
}

impl Settings {
    fn origins(&self) -> anyhow::Result<(Url, Url)> {
        if let Some(origin) = &self.api_origin {
            let url =
                Url::parse(origin).map_err(|_| anyhow::anyhow!("Invalid QQ Bot API origin"))?;
            let host = url.host_str().unwrap_or_default();
            let loopback = host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            anyhow::ensure!(
                url.scheme() == "http"
                    && loopback
                    && url.port().is_some()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "QQ Bot API fixture origin must be a loopback HTTP listener"
            );
            return Ok((url.clone(), url));
        }
        Ok((
            Url::parse("https://bots.qq.com/").expect("fixed QQ Bot token origin"),
            Url::parse("https://api.sgroup.qq.com/").expect("fixed QQ Bot API origin"),
        ))
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.app_id.trim().is_empty()
                && self.app_id.len() <= 128
                && !self.app_id.chars().any(char::is_control),
            "QQ Bot app ID is required"
        );
        self.origins()?;
        if let Some(home) = &self.home {
            anyhow::ensure!(
                !home.chat.trim().is_empty() && !home.chat.chars().any(char::is_control),
                "Invalid QQ Bot home chat"
            );
        }
        Ok(())
    }
}

fn configure(root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    let package_version = package_version(root)?;
    let policy = settings.access.clone();
    let document = serde_json::to_value(&settings)?;
    Ok(StockConfiguration {
        settings: document,
        policy,
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(Value::Null)),
            package_version,
        }),
    })
}

fn package_version(root: &Path) -> anyhow::Result<String> {
    let status = MessagingPackageStatus::inspect(root, "qqbot")
        .ok_or_else(|| anyhow::anyhow!("Unsupported QQ Bot catalog package"))?;
    match status {
        MessagingPackageStatus::Enabled => {}
        MessagingPackageStatus::Missing => {
            anyhow::bail!("QQ Bot catalog package is not installed in this profile")
        }
        MessagingPackageStatus::Disabled => {
            anyhow::bail!("QQ Bot catalog package is installed but disabled")
        }
        other => anyhow::bail!("QQ Bot catalog package is unavailable ({other:?})"),
    }
    plugins::installed(root)?
        .into_iter()
        .find(|plugin| plugin.name == "qqbot")
        .map(|plugin| plugin.version)
        .ok_or_else(|| anyhow::anyhow!("QQ Bot catalog package version is unavailable"))
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    ["app_id", "api_origin"]
        .into_iter()
        .any(|key| previous.get(key) != next.get(key))
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
    package_version: String,
}

struct Connection {
    api: Api,
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

struct QqBot(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                prompt_text: PROMPT_TEXT,
                ..Capabilities::TEXT
            },
        }
    }

    fn verification_status(&self) -> Option<Value> {
        Some(lock(&self.status).clone())
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(std::future::ready(Err(ConnectionFailure::Credentials)))
    }

    fn connect_enrolled(
        &self,
        credential: EnrollmentCredential,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            let (token_origin, api_origin) = self
                .settings
                .origins()
                .map_err(|_| ConnectionFailure::Configuration)?;
            let api = Api::new(
                token_origin,
                api_origin,
                self.settings.app_id.clone(),
                credential.secret().to_owned(),
            );
            let token = api.token(&cancel).await.map_err(connection_failure)?;
            let bot = api
                .bot_info(&token, &cancel)
                .await
                .map_err(connection_failure)?;
            *lock(&self.status) = json!({
                "app_id": self.settings.app_id,
                "bot_id": bot.id,
                "bot_name": bot.username,
                "package_version": self.package_version,
                "ready": false,
            });
            let connection = Connection {
                api,
                settings: self.settings.clone(),
                status: self.status.clone(),
            };
            Ok(VerifiedAdapter {
                account: self.settings.app_id.clone(),
                adapter: Arc::new(QqBot(Arc::new(connection))),
            })
        })
    }
}

fn connection_failure(error: ApiError) -> ConnectionFailure {
    match error {
        ApiError::Cancelled => ConnectionFailure::Stopped,
        ApiError::Credentials => ConnectionFailure::Credentials,
        ApiError::Configuration => ConnectionFailure::Configuration,
        ApiError::RateLimited { .. }
        | ApiError::Retryable
        | ApiError::Network
        | ApiError::Uncertain => ConnectionFailure::Retryable,
        ApiError::Rejected { .. } => ConnectionFailure::Configuration,
    }
}

impl Adapter for QqBot {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        let origin = self.0.settings.origins().ok().and_then(|(_, api)| {
            (api.scheme() == "https").then(|| api.origin().ascii_serialization())
        });
        Some(VerifiedInstallation {
            installation: self.0.settings.app_id.clone(),
            tenant: None,
            application: Some(self.0.settings.app_id.clone()),
            receiver: Some(format!("qqbot:{}", self.0.settings.app_id)),
            origin,
            device: None,
            local_client: None,
        })
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move { socket::serve(self.0.clone(), ingress, cancel).await })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(intent)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(async move { delivery::send(&self.0, attempt, &ingress, &cancel).await })
    }
}
