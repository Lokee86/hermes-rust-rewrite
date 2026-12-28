use super::{
    ConnectionFailure as Failure, DEADLINE, EnrollmentCredential, Identity, MAX_FRAME,
};
use crate::wire;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Url, header::HeaderValue};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fmt::Write,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Error, client::IntoClientRequest, protocol::WebSocketConfig},
};

const MAX_ENROLLMENT: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Issued {
    gateway_id: String,
    tenant: String,
    secret: String,
}

// Only this record enters the owner's credential store. It is never a setting.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    identity: Identity,
    secret: String,
}

pub(super) struct Opened {
    pub socket: wire::Socket,
    pub origin: String,
    pub limits: wire::Limits,
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn token(value: &str) -> bool {
    (1..=MAX_ENROLLMENT).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

impl Identity {
    pub(super) fn endpoint(&self) -> Result<Url> {
        ensure!(
            identifier(&self.gateway_id) && identifier(&self.tenant) && identifier(&self.bot_id),
            "Invalid Relay identity"
        );
        let mut url =
            Url::parse(&self.connector).map_err(|_| anyhow::anyhow!("Invalid Relay URL"))?;
        ensure!(
            url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(url.path(), "/" | "/relay" | "/relay/"),
            "Expected the connector origin or /relay"
        );
        let scheme = match url.scheme() {
            "https" | "wss" => "https",
            #[cfg(test)]
            "http" if url.host_str() == Some("127.0.0.1") => "http",
            _ => anyhow::bail!("Relay requires TLS"),
        };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("Invalid Relay URL"))?;
        url.set_path("/relay");
        Ok(url)
    }

    /// Redeem a single-use enrollment token with an owner-supplied identity bearer.
    /// Pass the opaque result directly to the private owner's enrollment lease.
    pub async fn enroll(&self, bearer: &str, once: &str) -> Result<EnrollmentCredential> {
        let mut endpoint = self.endpoint()?;
        endpoint.set_path("/relay/enroll");
        ensure!(
            token(bearer) && token(once),
            "Invalid Relay enrollment tokens"
        );
        let client = reqwest::Client::builder()
            .timeout(DEADLINE)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| anyhow::anyhow!("Could not initialize Relay enrollment"))?;
        let mut response = client
            .post(endpoint)
            .bearer_auth(bearer)
            .header("Accept", "application/json")
            .json(&json!({"enrollmentToken": once, "gatewayId": self.gateway_id}))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Relay enrollment request failed"))?;
        ensure!(
            response.status().is_success(),
            "Relay refused enrollment ({})",
            response.status().as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Incomplete Relay enrollment"))?
        {
            ensure!(
                chunk.len() <= MAX_ENROLLMENT - bytes.len(),
                "Oversized Relay enrollment"
            );
            bytes.extend_from_slice(&chunk);
        }
        let issued: Issued = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid Relay enrollment response"))?;
        ensure!(
            issued.gateway_id == self.gateway_id
                && issued.tenant == self.tenant
                && token(&issued.secret),
            "Relay did not confirm the requested enrollment"
        );
        Ok(EnrollmentCredential::new(serde_json::to_string(&Grant {
            identity: self.clone(),
            secret: issued.secret,
        })?)?)
    }

    /// Avoid synchronized dials when a gateway process restarts a number of
    /// identities. The owner still controls backoff and credential refusals.
    pub(super) fn dial_delay(&self) -> std::time::Duration {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        (&self.tenant, &self.gateway_id, &self.bot_id).hash(&mut hash);
        std::time::Duration::from_millis(hash.finish() % 250)
    }

    pub(super) async fn open(
        &self,
        credential: EnrollmentCredential,
    ) -> Result<Opened, wire::Closed> {
        let mut url = self
            .endpoint()
            .map_err(|_| wire::Closed::from(Failure::Configuration))?;
        let origin = url.origin().ascii_serialization();
        url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| wire::Closed::from(Failure::Configuration))?;
        let grant: Grant = serde_json::from_str(credential.secret())
            .map_err(|_| wire::Closed::from(Failure::Credentials))?;
        if grant.identity != *self || !token(&grant.secret) {
            return Err(Failure::Credentials.into());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| wire::Closed::from(Failure::Configuration))?
            .as_secs();
        let authorization = authorization(&grant, now)?;
        let mut socket = dial(&url, &authorization).await?;
        let limits = match wire::handshake_ended(&mut socket, self).await {
            // A cold connector may close before provisioning is visible. Give
            // it one paced redial inside connect_enrolled's deadline. Repeated
            // refusals still stop the owner instead of retrying a revoked grant.
            Err(wire::Closed { failure: Failure::Credentials, .. }) => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                socket = dial(&url, &authorization).await?;
                wire::handshake_ended(&mut socket, self).await?
            }
            result => result?,
        };
        Ok(Opened {
            socket,
            origin,
            limits,
        })
    }
}

async fn dial(url: &Url, authorization: &HeaderValue) -> Result<wire::Socket, Failure> {
    // Build a new upgrade request so every socket gets its own WebSocket nonce.
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| Failure::Configuration)?;
    request
        .headers_mut()
        .insert(reqwest::header::AUTHORIZATION, authorization.clone());
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME));
    connect_async_with_config(request, Some(config), false)
        .await
        .map(|(socket, _)| socket)
        .map_err(connect_error)
}

fn connect_error(error: Error) -> Failure {
    match error {
        Error::Http(response) if matches!(response.status().as_u16(), 401 | 403) => {
            Failure::Credentials
        }
        Error::Http(response) if response.status().is_redirection() => Failure::Configuration,
        _ => Failure::Retryable,
    }
}

fn authorization(grant: &Grant, now: u64) -> Result<HeaderValue, Failure> {
    let mut signed = format!("{}:{}", grant.identity.gateway_id, now + 300);
    let key = hmac::Key::new(hmac::HMAC_SHA256, grant.secret.as_bytes());
    let tag = hmac::sign(&key, signed.as_bytes());
    signed.push(':');
    for byte in tag.as_ref() {
        write!(&mut signed, "{byte:02x}").map_err(|_| Failure::Configuration)?;
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {}", URL_SAFE_NO_PAD.encode(signed)))
        .map_err(|_| Failure::Configuration)?;
    header.set_sensitive(true);
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::Response;

    #[test]
    fn socket_refusals_stop_credentials_and_redirects_but_retry_outages() {
        for (status, expected) in [
            (401, Failure::Credentials),
            (403, Failure::Credentials),
            (307, Failure::Configuration),
            (503, Failure::Retryable),
        ] {
            let response = Response::builder().status(status).body(None).unwrap();
            assert_eq!(connect_error(Error::Http(Box::new(response))), expected);
        }
    }
}
