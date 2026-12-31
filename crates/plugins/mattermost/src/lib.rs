//! Optional Mattermost adapter for the native profile gateway.
mod api;
mod delivery;
mod socket;
mod store;

#[cfg(test)]
mod tests;

use api::Api;
pub use api::ApiError;
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, PromptText, Room, SendAttempt, StockAdapter,
    StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::IpAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "mattermost";
const MAX_TEXT: usize = 4_000;
const PROMPT_TEXT: PromptText = PromptText {
    limit: MAX_TEXT,
    escaped: false,
};

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[store::TABLE],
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
    pub server_url: String,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
}

impl Settings {
    fn origin(&self) -> anyhow::Result<Url> {
        let mut url = Url::parse(&self.server_url)
            .map_err(|_| anyhow::anyhow!("Invalid Mattermost server URL"))?;
        let host = url.host_str().unwrap_or_default();
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        anyhow::ensure!(
            (url.scheme() == "https" || (url.scheme() == "http" && loopback))
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "Mattermost server URL must be HTTPS or a loopback HTTP URL"
        );
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(url)
    }

    fn validate(&self) -> anyhow::Result<()> {
        self.origin()?;
        if let Some(home) = &self.home {
            anyhow::ensure!(
                !home.chat.trim().is_empty() && !home.chat.chars().any(char::is_control),
                "Invalid Mattermost home chat"
            );
        }
        Ok(())
    }
}

fn configure(_root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    let policy = settings.access.clone();
    let document = serde_json::to_value(&settings)?;
    Ok(StockConfiguration {
        settings: document,
        policy,
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(Value::Null)),
        }),
    })
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    previous.get("server_url") != next.get("server_url")
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

struct Connection {
    api: Api,
    settings: Settings,
    auth_token: String,
    user_id: String,
    username: String,
    status: Arc<Mutex<Value>>,
}

struct Mattermost(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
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
            let api = Api::new(origin, credential.secret().to_owned());
            let user = api.me(&cancel).await.map_err(connection_failure)?;
            *lock(&self.status) = json!({
                "server_url": self.settings.server_url,
                "user_id": user.id,
                "username": user.username,
                "ready": false,
            });
            let connection = Connection {
                api,
                settings: self.settings.clone(),
                auth_token: credential.secret().to_owned(),
                user_id: user.id.clone(),
                username: user.username,
                status: self.status.clone(),
            };
            Ok(VerifiedAdapter {
                account: user.id,
                adapter: Arc::new(Mattermost(Arc::new(connection))),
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

impl Adapter for Mattermost {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        let origin =
            self.0.settings.origin().ok().and_then(|url| {
                (url.scheme() == "https").then(|| url.origin().ascii_serialization())
            });
        Some(VerifiedInstallation {
            installation: self.0.user_id.clone(),
            tenant: None,
            application: Some(self.0.user_id.clone()),
            receiver: Some(format!("mattermost:{}", self.0.user_id)),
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

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn settings(server_url: &str) -> Settings {
        Settings {
            server_url: server_url.into(),
            access: Default::default(),
            home: None,
        }
    }

    #[test]
    fn origin_requires_tls_off_loopback() {
        assert!(settings("https://mm.example.com").origin().is_ok());
        assert!(settings("http://mm.example.com").origin().is_err());
        assert!(settings("http://127.0.0.1:8065").origin().is_ok());
    }

    #[test]
    fn validation_rejects_unsafe_urls_and_bad_home() {
        use mercury_gateway_core::messaging::{Room, RoomKind};
        assert!(settings("http://mm.example.com").validate().is_err());
        let mut bad_home = settings("https://mm.example.com");
        bad_home.home = Some(Room {
            kind: RoomKind::Direct,
            chat: " ".into(),
            thread: None,
        });
        assert!(bad_home.validate().is_err());
    }

    #[test]
    fn credential_replacement_tracks_the_server_url() {
        assert!(replace_credential(
            &serde_json::json!({"server_url": "a"}),
            &serde_json::json!({"server_url": "b"})
        ));
        assert!(!replace_credential(
            &serde_json::json!({"server_url": "a"}),
            &serde_json::json!({"server_url": "a"})
        ));
    }

    #[test]
    fn the_descriptor_advertises_prompt_text() {
        let factory = Factory {
            settings: settings("https://mm.example.com"),
            status: Arc::new(Mutex::new(Value::Null)),
        };
        assert_eq!(factory.descriptor().capabilities.prompt_text, PROMPT_TEXT);
    }

    #[test]
    fn verified_installation_reports_the_tls_origin() {
        let connection = Connection {
            api: api::Api::new("https://mm.example.com".parse().unwrap(), "t".into()),
            settings: settings("https://mm.example.com"),
            auth_token: "t".into(),
            user_id: "bot-user".into(),
            username: "bot".into(),
            status: Arc::new(Mutex::new(Value::Null)),
        };
        let adapter = Mattermost(Arc::new(connection));
        let installation = adapter.verified_installation().expect("installation");
        assert_eq!(
            installation.origin.as_deref(),
            Some("https://mm.example.com")
        );
    }

    #[test]
    fn transport_starts_not_ready() {
        let connection = Connection {
            api: api::Api::new("https://mm.example.com".parse().unwrap(), "t".into()),
            settings: settings("https://mm.example.com"),
            auth_token: "t".into(),
            user_id: "bot".into(),
            username: "bot".into(),
            status: Arc::new(Mutex::new(Value::Null)),
        };
        let adapter = Mattermost(Arc::new(connection));
        assert!(!adapter.initial_transport_ready());
    }
}
