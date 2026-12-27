//! The provider route one web or media tool may use.
//!
//! A route is captured once from the turn's originally selected provider (before any fallback),
//! then used both to advertise a tool and to run its call. It carries the resolved endpoint,
//! wire protocol, model capabilities and a detached request client, so a chat fallback can never
//! move a tool onto another account or endpoint. It also remembers the profile's saved provider
//! record so a call whose approval waited can refuse a destination that changed meanwhile.
use crate::{
    provider::{Config, Protocol, Provider, media::MediaClient},
    settings::ProfileSettings,
};
use std::{collections::BTreeMap, path::Path, sync::Arc};

/// The active provider record in the profile's endpoint store (see gateway `provider::ACTIVE`).
const ACTIVE_PROVIDER: &str = "active";

/// A captured provider route for the media tools. `client` is `None` for a listing (no live
/// request is made from a listing) or for a route whose original sign-in failed.
#[derive(Clone)]
pub struct Route {
    pub(crate) endpoint: String,
    pub(crate) model: String,
    pub(crate) protocol: Protocol,
    pub(crate) images: Option<bool>,
    pub(crate) pdf: Option<bool>,
    catalog_image_output: BTreeMap<String, Option<bool>>,
    pub(crate) credentialed: bool,
    pub(crate) host: String,
    pub(crate) client: Option<Arc<MediaClient>>,
    pub(crate) profile_provider: String,
}

impl Route {
    /// Provider startup can already have switched accounts before returning to the turn.
    pub(crate) fn for_turn(provider: &Provider, profile: &Path, original: &Config) -> Self {
        if provider.is_fallback() {
            return Self::unresolved(original);
        }
        Self::of(provider, profile)
    }

    /// Capture the route of a resolved turn provider, before any fallback can replace it.
    pub(crate) fn of(provider: &Provider, profile: &Path) -> Self {
        let client = MediaClient::new(provider);
        let classification = crate::fallback::classify_route(provider);
        let config = client.config();
        let host = client
            .endpoint()
            .host_str()
            .unwrap_or("the configured provider")
            .to_owned();
        let credentialed = credentialed(config, classification.auth_family.clone());
        let catalog_image_output = catalog_image_output(crate::models::cached_catalog(config));
        let model = config.model.trim().to_owned();
        let endpoint = client.endpoint().to_string();
        let protocol = client.protocol();
        Self {
            endpoint,
            model,
            protocol,
            images: classification.images,
            pdf: classification.pdf,
            catalog_image_output,
            credentialed,
            host,
            client: Some(Arc::new(client)),
            profile_provider: profile_provider_fingerprint(profile),
        }
    }

    /// The route of the profile's configured provider when no turn is running (for `tools.show`).
    /// No credential resolution or network request happens here: state is judged from the
    /// configuration and cached catalog only.
    pub fn from_config(config: &Config) -> Self {
        match Provider::new_with_options(config.clone(), Default::default()) {
            Ok(provider) => Self::of_listing(&provider, config),
            Err(_) => Self::unresolved(config),
        }
    }

    fn of_listing(provider: &Provider, config: &Config) -> Self {
        let client = MediaClient::new(provider);
        let classification = crate::fallback::classify_route(provider);
        let host = client
            .endpoint()
            .host_str()
            .unwrap_or("the configured provider")
            .to_owned();
        let credentialed = credentialed(config, classification.auth_family.clone());
        Self {
            endpoint: client.endpoint().to_string(),
            model: config.model.trim().to_owned(),
            protocol: client.protocol(),
            images: classification.images,
            pdf: classification.pdf,
            catalog_image_output: catalog_image_output(crate::models::cached_catalog(config)),
            credentialed,
            host,
            client: None,
            profile_provider: String::new(),
        }
    }

    /// The configured route whose original sign-in failed; tools report it unavailable instead
    /// of borrowing the chat fallback's account.
    pub(crate) fn unresolved(config: &Config) -> Self {
        let host = reqwest::Url::parse(config.base_url.trim())
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| "the configured provider".into());
        Self {
            endpoint: config.base_url.trim().to_owned(),
            model: config.model.trim().to_owned(),
            protocol: Protocol::OpenAi,
            images: None,
            pdf: None,
            catalog_image_output: catalog_image_output(crate::models::cached_catalog(config)),
            credentialed: false,
            host,
            client: None,
            profile_provider: String::new(),
        }
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// The image model this route generates with: the explicit `image_model` setting, or the
    /// selected chat model when the catalog advertises image output for it. A catalog row that
    /// explicitly denies image output refuses the model; an unknown row is trusted only when the
    /// profile named it.
    pub(crate) fn image_model(&self, settings: &ProfileSettings) -> Option<String> {
        let explicit = settings.image_model.trim();
        if !explicit.is_empty() {
            return (self.catalog_image_output.get(explicit) != Some(&Some(false)))
                .then(|| explicit.to_owned());
        }
        (self.catalog_image_output.get(self.model.as_str()) == Some(&Some(true)))
            .then(|| self.model.clone())
    }

    /// The provider's own refusal reason with credentials masked, for a failed exchange.
    pub(crate) fn error_text(&self, reply: &crate::media_tools::Reply) -> String {
        self.client
            .as_ref()
            .map(|client| client.error_text(reply))
            .unwrap_or_default()
    }
}

/// Construct a route for a report test without a live provider connection.
#[cfg(test)]
pub(crate) fn fixture_route(
    model: &str,
    protocol: Protocol,
    images: Option<bool>,
    pdf: Option<bool>,
    credentialed: bool,
    endpoint: &str,
    image_models: &[(&str, Option<bool>)],
) -> Route {
    Route {
        endpoint: endpoint.to_owned(),
        model: model.to_owned(),
        protocol,
        images,
        pdf,
        catalog_image_output: image_models
            .iter()
            .map(|(id, capable)| ((*id).to_owned(), *capable))
            .collect(),
        credentialed,
        host: "fixture-host".into(),
        client: None,
        profile_provider: String::new(),
    }
}

fn catalog_image_output(models: Option<Vec<crate::models::Model>>) -> BTreeMap<String, Option<bool>> {
    models.into_iter().flatten().map(|model| (model.id, model.supports_image_output)).collect()
}

#[test]
fn catalog_image_output_preserves_known_and_unknown_models() {
    assert!(catalog_image_output(None).is_empty());
    let entries = [("chat", Some(false)), ("art", Some(true)), ("unknown", None)];
    let models = entries.map(|(id, supports_image_output)| crate::models::Model {
        id: id.into(), supports_image_output, ..Default::default()
    });
    assert_eq!(catalog_image_output(Some(models.into())), BTreeMap::from(entries.map(|(id, flag)| (id.to_owned(), flag))));
}

fn credentialed(config: &Config, auth: crate::fallback::AuthFamily) -> bool {
    use crate::fallback::AuthFamily;
    if !config.api_key.trim().is_empty() {
        return true;
    }
    match auth {
        AuthFamily::Local | AuthFamily::PluginProxy => true,
        AuthFamily::ManagedOAuth => {
            crate::portal::is_available()
                || crate::accounts::for_base_url(&config.base_url).is_some()
        }
        AuthFamily::ApiKey => false,
    }
}

/// The profile's saved active provider record as a metadata fingerprint (base URL, model, key
/// presence, kind), never the credential itself.
fn profile_provider_fingerprint(profile: &Path) -> String {
    crate::credentials::EndpointStore::open(&profile.join("providers"))
        .ok()
        .and_then(|store| store.snapshot().ok())
        .and_then(|snapshot| {
            snapshot
                .profiles()
                .into_iter()
                .find(|row| row.id == ACTIVE_PROVIDER)
        })
        .map(|row| {
            format!(
                "{}|{}|{}|{}",
                row.base_url,
                row.model,
                row.has_key,
                row.kind.as_str()
            )
        })
        .unwrap_or_default()
}

/// Whether a waited approval's tool still runs on the settings and destination it was approved
/// for: the same route settings, the same file permission, and the same saved provider record.
pub(crate) fn route_changed(
    before: &ProfileSettings,
    after: &ProfileSettings,
    route: &Route,
    profile: &Path,
) -> bool {
    let unchanged = before.web_tools == after.web_tools
        && before.web_search_url == after.web_search_url
        && before.media_tools == after.media_tools
        && before.image_generation == after.image_generation
        && before.image_model == after.image_model
        && before.speech_model == after.speech_model
        && before.speech_voice == after.speech_voice
        && before.file_tools == after.file_tools;
    !unchanged || route.profile_provider != profile_provider_fingerprint(profile)
}
