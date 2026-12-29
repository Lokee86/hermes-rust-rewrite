use mercury_gateway_core::messaging::runtime::now;
use reqwest::{Client, StatusCode, Url, header};
use serde_json::{Value, json};
use std::{sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_SKEW_MS: i64 = 60_000;

#[derive(Clone, Debug)]
pub struct BotInfo {
    pub app_name: Option<String>,
    pub open_id: Option<String>,
    pub tenant_key: Option<String>,
}

#[derive(Debug)]
pub enum ApiError {
    Cancelled,
    Credentials,
    Configuration,
    RateLimited { retry_after: Duration },
    Retryable,
    Network,
    Rejected { code: i64, message: String },
    ReplyTargetMissing,
    Uncertain,
}

pub struct Api {
    origin: Url,
    app_id: String,
    app_secret: String,
    client: Client,
    token: Mutex<Option<(String, i64)>>,
}

impl Api {
    pub fn new(origin: Url, app_id: String, app_secret: String) -> Self {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            origin,
            app_id,
            app_secret,
            client,
            token: Mutex::new(None),
        }
    }

    fn url(&self, path: &str) -> Result<Url, ApiError> {
        self.origin.join(path).map_err(|_| ApiError::Configuration)
    }

    pub async fn tenant_token(&self, cancel: &CancellationToken) -> Result<String, ApiError> {
        if let Some((token, expires)) = self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && expires > now() + TOKEN_SKEW_MS
        {
            return Ok(token);
        }
        let url = self.url("/open-apis/auth/v3/tenant_access_token/internal")?;
        let request = self.client.post(url).json(&json!({
            "app_id": self.app_id,
            "app_secret": self.app_secret,
        }));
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
        let value: Value =
            serde_json::from_str(&text).map_err(|_| http_failure(status, retry_after))?;
        let code = value["code"].as_i64().unwrap_or(0);
        if code != 0 {
            return Err(code_failure(code, &value, retry_after));
        }
        let token = value["tenant_access_token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or(ApiError::Uncertain)?
            .to_owned();
        let expire = value["expire"].as_i64().unwrap_or(7_200).max(60);
        *self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((token.clone(), now() + expire * 1_000));
        Ok(token)
    }

    pub async fn bot_info(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<BotInfo, ApiError> {
        let url = self.url("/open-apis/bot/v3/info")?;
        let request = self.client.get(url).bearer_auth(token);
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
        let value: Value =
            serde_json::from_str(&text).map_err(|_| http_failure(status, retry_after))?;
        let code = value["code"].as_i64().unwrap_or(0);
        if code != 0 {
            return Err(code_failure(code, &value, retry_after));
        }
        let bot = value.get("bot").unwrap_or(&value["data"]["bot"]);
        Ok(BotInfo {
            app_name: bot["app_name"]
                .as_str()
                .or_else(|| bot["bot_name"].as_str())
                .map(str::to_owned),
            open_id: bot["open_id"].as_str().map(str::to_owned),
            tenant_key: bot["tenant_key"].as_str().map(str::to_owned),
        })
    }

    pub async fn send_message(
        &self,
        token: &str,
        body: &Value,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
        let url = self.url("/open-apis/im/v1/messages?receive_id_type=chat_id")?;
        let request = self.client.post(url).bearer_auth(token).json(body);
        self.message_response(request, cancel).await
    }

    pub async fn reply_message(
        &self,
        token: &str,
        message_id: &str,
        body: &Value,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
        let url = self.url(&format!("/open-apis/im/v1/messages/{message_id}/reply"))?;
        let request = self.client.post(url).bearer_auth(token).json(body);
        self.message_response(request, cancel).await
    }

    async fn message_response(
        &self,
        request: reqwest::RequestBuilder,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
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
        let value: Value =
            serde_json::from_str(&text).map_err(|_| http_failure(status, retry_after))?;
        let code = value["code"].as_i64().unwrap_or(0);
        if code != 0 {
            if matches!(code, 230_011 | 231_003) {
                return Err(ApiError::ReplyTargetMissing);
            }
            return Err(code_failure(code, &value, retry_after));
        }
        value["data"]["message_id"]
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

fn code_failure(code: i64, value: &Value, retry_after: Option<Duration>) -> ApiError {
    let message = value["msg"]
        .as_str()
        .or_else(|| value["message"].as_str())
        .unwrap_or("Feishu API error")
        .to_owned();
    match code {
        99_991_400 | 99_991_401 => ApiError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        99_991_661 | 99_991_663 | 99_991_664 | 99_991_668 => ApiError::Credentials,
        _ => ApiError::Rejected { code, message },
    }
}
