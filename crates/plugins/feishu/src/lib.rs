//! Optional Feishu/Lark adapter for the native profile gateway.
mod api;
mod delivery;
mod intake;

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

const PLATFORM: &str = "feishu";
const MAX_TEXT: usize = 4_000;
const PROMPT_TEXT: PromptText = PromptText {
    limit: MAX_TEXT,
    escaped: false,
};

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[],
    configure,
    replace_credential,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn default_domain() -> String {
    "feishu".into()
}

fn default_webhook_port() -> u16 {
    8765
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub app_id: String,
    #[serde(default = "default_domain")]
    pub domain: String,
    #[serde(default)]
    pub verification_token: Option<String>,
    #[serde(default)]
    pub encrypt_key: Option<String>,
    #[serde(default = "default_webhook_port")]
    pub webhook_port: u16,
    #[serde(default)]
    pub api_origin: Option<String>,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
}

impl Settings {
    fn origin(&self) -> anyhow::Result<Url> {
        if let Some(origin) = &self.api_origin {
            let url =
                Url::parse(origin).map_err(|_| anyhow::anyhow!("Invalid Feishu API origin"))?;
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
                "Feishu API fixture origin must be a loopback HTTP listener"
            );
            return Ok(url);
        }
        let origin = match self.domain.as_str() {
            "feishu" => "https://open.feishu.cn/",
            "lark" => "https://open.larksuite.com/",
            _ => anyhow::bail!("Feishu domain must be feishu or lark"),
        };
        Ok(Url::parse(origin).expect("fixed Feishu origin"))
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.app_id.trim().is_empty()
                && self.app_id.len() <= 128
                && !self.app_id.chars().any(char::is_control),
            "Feishu app ID is required"
        );
        anyhow::ensure!(
            matches!(self.domain.as_str(), "feishu" | "lark"),
            "Feishu domain must be feishu or lark"
        );
        for (name, value) in [
            ("verification token", &self.verification_token),
            ("encrypt key", &self.encrypt_key),
        ] {
            if let Some(value) = value {
                anyhow::ensure!(
                    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control),
                    "Invalid Feishu {name}"
                );
            }
        }
        self.origin()?;
        if let Some(home) = &self.home {
            anyhow::ensure!(
                !home.chat.trim().is_empty() && !home.chat.chars().any(char::is_control),
                "Invalid Feishu home chat"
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
    let status = MessagingPackageStatus::inspect(root, "feishu")
        .ok_or_else(|| anyhow::anyhow!("Unsupported Feishu/Lark catalog package"))?;
    match status {
        MessagingPackageStatus::Enabled => {}
        MessagingPackageStatus::Missing => {
            anyhow::bail!("Feishu/Lark catalog package is not installed in this profile")
        }
        MessagingPackageStatus::Disabled => {
            anyhow::bail!("Feishu/Lark catalog package is installed but disabled")
        }
        other => anyhow::bail!("Feishu/Lark catalog package is unavailable ({other:?})"),
    }
    plugins::installed(root)?
        .into_iter()
        .find(|plugin| plugin.name == "feishu")
        .map(|plugin| plugin.version)
        .ok_or_else(|| anyhow::anyhow!("Feishu/Lark catalog package version is unavailable"))
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    ["app_id", "domain", "api_origin"]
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
    bot_open_id: Option<String>,
    tenant_key: Option<String>,
    status: Arc<Mutex<Value>>,
}

struct Feishu(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                interactive_prompts: true,
                threads: true,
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
            let origin = self
                .settings
                .origin()
                .map_err(|_| ConnectionFailure::Configuration)?;
            let api = Api::new(
                origin.clone(),
                self.settings.app_id.clone(),
                credential.secret().to_owned(),
            );
            let token = api
                .tenant_token(&cancel)
                .await
                .map_err(connection_failure)?;
            let bot = api
                .bot_info(&token, &cancel)
                .await
                .map_err(connection_failure)?;
            *lock(&self.status) = json!({
                "app_id": self.settings.app_id,
                "domain": self.settings.domain,
                "bot_name": bot.app_name,
                "bot_open_id": bot.open_id,
                "tenant_key": bot.tenant_key,
                "package_version": self.package_version,
                "webhook_port": self.settings.webhook_port,
                "webhook_path": intake::WEBHOOK_PATH,
                "ready": false,
            });
            let connection = Connection {
                api,
                settings: self.settings.clone(),
                bot_open_id: bot.open_id,
                tenant_key: bot.tenant_key,
                status: self.status.clone(),
            };
            Ok(VerifiedAdapter {
                account: self.settings.app_id.clone(),
                adapter: Arc::new(Feishu(Arc::new(connection))),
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
        ApiError::Rejected { .. } | ApiError::ReplyTargetMissing => {
            ConnectionFailure::Configuration
        }
    }
}

impl Adapter for Feishu {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        let origin = self.0.settings.origin().ok();
        let origin = origin
            .filter(|url| url.scheme() == "https")
            .map(|url| url.origin().ascii_serialization());
        Some(VerifiedInstallation {
            installation: self.0.settings.app_id.clone(),
            tenant: self.0.tenant_key.clone(),
            application: Some(self.0.settings.app_id.clone()),
            receiver: Some(format!("feishu:{}", self.0.settings.app_id)),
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
        Box::pin(async move { intake::serve(self.0.clone(), ingress, cancel).await })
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
