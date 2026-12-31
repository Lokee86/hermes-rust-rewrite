use base64::{Engine, engine::general_purpose::STANDARD};
use mercury_gateway_core::messaging::runtime::valid_id;
use reqwest::{Client, Response, StatusCode, Url, header};
use serde_json::Value;
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE: usize = 64 * 1024;
const MAX_ERROR: usize = 4 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Auth {
    Bearer(String),
    Basic(String),
}

impl Auth {
    pub fn parse(secret: &str) -> Result<Self, ApiError> {
        let secret = secret.trim();
        if secret.is_empty() || secret.len() > 4096 || secret.chars().any(char::is_control) {
            return Err(ApiError::Credentials);
        }
        if let Some((user, password)) = secret.split_once(':') {
            if user.is_empty() || password.is_empty() {
                return Err(ApiError::Credentials);
            }
            let encoded = STANDARD.encode(secret.as_bytes());
            return Ok(Self::Basic(format!("Basic {encoded}")));
        }
        Ok(Self::Bearer(format!("Bearer {secret}")))
    }

    fn header(&self) -> &str {
        match self {
            Self::Bearer(value) | Self::Basic(value) => value,
        }
    }

    pub fn is_basic(&self) -> bool {
        matches!(self, Self::Basic(_))
    }
}

#[derive(Clone, Debug)]
pub struct PublishReceipt {
    pub id: Option<String>,
    pub topic: Option<String>,
}

#[derive(Debug)]
pub enum ApiError {
    Cancelled,
    Credentials,
    Configuration,
    RateLimited { retry_after: Duration },
    Retryable,
    Network,
    Rejected { status: u16, message: String },
    Uncertain,
}

pub struct Api {
    endpoint: Url,
    auth: Auth,
    publish_client: Client,
    stream_client: Client,
}

impl Api {
    pub fn new(endpoint: Url, secret: &str, ca_cert: Option<&Path>) -> Result<Self, ApiError> {
        let auth = Auth::parse(secret)?;
        if auth.is_basic() && endpoint.scheme() != "https" {
            return Err(ApiError::Configuration);
        }
        let mut publish = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(PUBLISH_TIMEOUT);
        let mut stream = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT);
        if let Some(path) = ca_cert {
            let pem = std::fs::read(path).map_err(|_| ApiError::Configuration)?;
            let certs =
                reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| ApiError::Configuration)?;
            if certs.is_empty() {
                return Err(ApiError::Configuration);
            }
            for cert in certs {
                publish = publish.add_root_certificate(cert.clone());
                stream = stream.add_root_certificate(cert);
            }
        }
        Ok(Self {
            endpoint,
            auth,
            publish_client: publish.build().map_err(|_| ApiError::Configuration)?,
            stream_client: stream.build().map_err(|_| ApiError::Configuration)?,
        })
    }

    fn topic_url(&self, topic: &str, suffix: Option<&str>) -> Result<Url, ApiError> {
        let mut url = self.endpoint.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| ApiError::Configuration)?;
            segments.push(topic);
            if let Some(suffix) = suffix {
                segments.push(suffix);
            }
        }
        Ok(url)
    }

    pub async fn publish(
        &self,
        topic: &str,
        body: &str,
        markdown: bool,
        tag: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<PublishReceipt, ApiError> {
        let url = self.topic_url(topic, None)?;
        let mut request = self
            .publish_client
            .post(url)
            .header(header::AUTHORIZATION, self.auth.header())
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(body.to_owned());
        if markdown {
            request = request.header("X-Markdown", "true");
        }
        if let Some(tag) = tag {
            request = request.header("X-Tags", tag);
        }
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            response = request.send() => response.map_err(network_failure)?,
        };
        let status = response.status();
        let retry_after = retry_after(&response);
        let bytes = read_bounded(response, MAX_RESPONSE, cancel).await?;
        if !status.is_success() {
            return Err(http_failure(status, &bytes, retry_after));
        }
        let value: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        let id = value["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .map(str::to_owned);
        let returned_topic = value["topic"].as_str().map(str::to_owned);
        if returned_topic
            .as_deref()
            .is_some_and(|returned| returned != topic)
        {
            return Err(ApiError::Uncertain);
        }
        Ok(PublishReceipt {
            id,
            topic: returned_topic,
        })
    }

    pub async fn subscribe(
        &self,
        topic: &str,
        since: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Response, ApiError> {
        let url = self.topic_url(topic, Some("json"))?;
        let mut request = self
            .stream_client
            .get(url)
            .header(header::AUTHORIZATION, self.auth.header())
            .query(&[("poll", "false")]);
        if let Some(since) = since {
            request = request.query(&[("since", since)]);
        }
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            response = request.send() => response.map_err(network_failure)?,
        };
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let retry_after = retry_after(&response);
        let bytes = read_bounded(response, MAX_ERROR, cancel).await?;
        Err(http_failure(status, &bytes, retry_after))
    }
}

async fn read_bounded(
    mut response: Response,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ApiError> {
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            chunk = response.chunk() => chunk.map_err(network_failure)?,
        };
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(ApiError::Uncertain);
        }
        bytes.extend_from_slice(&chunk);
    }
}

fn network_failure(error: reqwest::Error) -> ApiError {
    if error.is_connect() {
        ApiError::Retryable
    } else if error.is_timeout() {
        ApiError::Uncertain
    } else {
        ApiError::Network
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| Duration::from_secs(seconds.max(1)))
}

fn http_failure(status: StatusCode, body: &[u8], retry_after: Option<Duration>) -> ApiError {
    let message = String::from_utf8_lossy(body)
        .chars()
        .take(200)
        .collect::<String>();
    match status {
        StatusCode::TOO_MANY_REQUESTS => ApiError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ApiError::Credentials,
        StatusCode::NOT_FOUND => ApiError::Configuration,
        StatusCode::REQUEST_TIMEOUT => ApiError::Uncertain,
        status if status.is_server_error() => ApiError::Uncertain,
        status => ApiError::Rejected {
            status: status.as_u16(),
            message,
        },
    }
}
