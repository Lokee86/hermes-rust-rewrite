use reqwest::{Client, StatusCode, Url, header};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum ApiError {
    Cancelled,
    Credentials,
    Configuration,
    RateLimited { retry_after: Duration },
    Retryable,
    Network,
    Rejected { code: i64, message: String },
    Uncertain,
}

pub struct User {
    pub id: String,
    pub username: String,
}

pub struct Api {
    origin: Url,
    token: String,
    client: Client,
}

impl Api {
    pub fn new(origin: Url, token: String) -> Self {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            origin,
            token,
            client,
        }
    }

    fn url(&self, path: &str) -> Result<Url, ApiError> {
        self.origin.join(path).map_err(|_| ApiError::Configuration)
    }

    pub fn websocket_url(
        &self,
        connection_id: Option<&str>,
        sequence: Option<&str>,
    ) -> Result<Url, ApiError> {
        let mut url = self.url("api/v4/websocket")?;
        match url.scheme() {
            "https" => url.set_scheme("wss").map_err(|_| ApiError::Configuration)?,
            "http" => url.set_scheme("ws").map_err(|_| ApiError::Configuration)?,
            _ => return Err(ApiError::Configuration),
        }
        {
            let mut query = url.query_pairs_mut();
            if let Some(connection_id) = connection_id {
                query.append_pair("connection_id", connection_id);
            }
            if let Some(sequence) = sequence {
                query.append_pair("sequence_number", sequence);
            }
        }
        Ok(url)
    }

    pub async fn me(&self, cancel: &CancellationToken) -> Result<User, ApiError> {
        let url = self.url("api/v4/users/me")?;
        let request = self
            .client
            .get(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            response = request.send() => response.map_err(|_| ApiError::Network)?,
        };
        let status = response.status();
        let retry_after = retry_after(&response);
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            text = response.text() => text.map_err(|_| ApiError::Network)?,
        };
        if !status.is_success() {
            return Err(http_failure(status, retry_after));
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| ApiError::Uncertain)?;
        let id = value["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(ApiError::Uncertain)?
            .to_owned();
        let username = value["username"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or(ApiError::Uncertain)?
            .to_owned();
        Ok(User { id, username })
    }

    pub async fn create_post(
        &self,
        channel_id: &str,
        root_id: Option<&str>,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
        let url = self.url("api/v4/posts")?;
        let mut body = json!({
            "channel_id": channel_id,
            "message": message,
        });
        if let Some(root_id) = root_id.filter(|root| !root.is_empty()) {
            body["root_id"] = json!(root_id);
        }
        let request = self
            .client
            .post(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .json(&body);
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            response = request.send() => response.map_err(|_| ApiError::Uncertain)?,
        };
        let status = response.status();
        let retry_after = retry_after(&response);
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            text = response.text() => text.map_err(|_| ApiError::Uncertain)?,
        };
        if status.is_server_error() {
            return Err(ApiError::Uncertain);
        }
        if !status.is_success() {
            return Err(http_failure(status, retry_after));
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| ApiError::Uncertain)?;
        value["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or(ApiError::Uncertain)
    }
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

fn http_failure(status: StatusCode, retry_after: Option<Duration>) -> ApiError {
    match status {
        StatusCode::TOO_MANY_REQUESTS => ApiError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ApiError::Credentials,
        status if status.is_server_error() => ApiError::Retryable,
        status => ApiError::Rejected {
            code: i64::from(status.as_u16()),
            message: status.to_string(),
        },
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn websocket_url_rewrites_the_tls_scheme() {
        let api = Api::new("https://mm.example.com".parse().unwrap(), "t".into());
        assert_eq!(api.websocket_url(None, None).unwrap().scheme(), "wss");
    }

    #[test]
    fn websocket_url_rewrites_the_plain_scheme() {
        let api = Api::new("http://localhost:8065".parse().unwrap(), "t".into());
        assert_eq!(api.websocket_url(None, None).unwrap().scheme(), "ws");
    }

    #[test]
    fn http_failure_only_retries_server_errors() {
        assert!(matches!(
            http_failure(StatusCode::BAD_GATEWAY, None),
            ApiError::Retryable
        ));
        match http_failure(StatusCode::BAD_REQUEST, None) {
            ApiError::Rejected { code, .. } => assert_eq!(code, 400),
            other => panic!("expected rejection, got {other:?}"),
        }
    }
}
