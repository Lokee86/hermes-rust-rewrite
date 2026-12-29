use mercury_gateway_core::messaging::runtime::now;
use reqwest::{Client, StatusCode, Url, header};
use serde_json::{Value, json};
use std::{sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_SKEW_MS: i64 = 60_000;

#[derive(Clone, Debug)]
pub struct BotInfo {
    pub id: Option<String>,
    pub username: Option<String>,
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
    Uncertain,
}

pub struct Api {
    token_origin: Url,
    api_origin: Url,
    app_id: String,
    client_secret: String,
    client: Client,
    token: Mutex<Option<(String, i64)>>,
}

impl Api {
    pub fn new(token_origin: Url, api_origin: Url, app_id: String, client_secret: String) -> Self {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            token_origin,
            api_origin,
            app_id,
            client_secret,
            client,
            token: Mutex::new(None),
        }
    }

    fn url(&self, origin: &Url, path: &str) -> Result<Url, ApiError> {
        origin.join(path).map_err(|_| ApiError::Configuration)
    }

    fn cached_token(&self, at: i64) -> Option<String> {
        self.token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|(_, expires)| *expires > at + TOKEN_SKEW_MS)
            .map(|(token, _)| token.clone())
    }

    pub async fn token(&self, cancel: &CancellationToken) -> Result<String, ApiError> {
        if let Some(token) = self.cached_token(now()) {
            return Ok(token);
        }
        let url = self.url(&self.token_origin, "/app/getAppAccessToken")?;
        let request = self.client.post(url).json(&json!({
            "appId": self.app_id,
            "clientSecret": self.client_secret,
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
        if let Some(code) = value["code"].as_i64().filter(|code| *code != 0) {
            return Err(code_failure(code, &value, retry_after));
        }
        if !status.is_success() {
            return Err(http_failure(status, retry_after));
        }
        let token = value["access_token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or(ApiError::Uncertain)?
            .to_owned();
        let expire = value["expires_in"]
            .as_i64()
            .or_else(|| value["expires_in"].as_str().and_then(|v| v.parse().ok()))
            .unwrap_or(7_200)
            .max(60);
        *self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
            token.clone(),
            now().saturating_add(expire.saturating_mul(1_000)),
        ));
        Ok(token)
    }

    pub async fn gateway_url(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
        let url = self.url(&self.api_origin, "/gateway")?;
        let value = self.get_json(url, token, cancel).await?;
        value["url"]
            .as_str()
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .ok_or(ApiError::Uncertain)
    }

    pub async fn bot_info(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<BotInfo, ApiError> {
        let url = self.url(&self.api_origin, "/users/@me")?;
        let value = self.get_json(url, token, cancel).await?;
        Ok(BotInfo {
            id: value["id"].as_str().map(str::to_owned),
            username: value["username"].as_str().map(str::to_owned),
        })
    }

    async fn get_json(
        &self,
        url: Url,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, ApiError> {
        let request = self
            .client
            .get(url)
            .header(header::AUTHORIZATION, format!("QQBot {token}"));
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
        if let Some(code) = value["code"].as_i64().filter(|code| *code != 0) {
            return Err(code_failure(code, &value, retry_after));
        }
        if !status.is_success() {
            return Err(http_failure(status, retry_after));
        }
        Ok(value)
    }

    pub async fn send_message(
        &self,
        token: &str,
        room: &mercury_gateway_core::messaging::Room,
        body: &Value,
        cancel: &CancellationToken,
    ) -> Result<String, ApiError> {
        let mut url = self.api_origin.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| ApiError::Configuration)?;
            match room.kind {
                mercury_gateway_core::messaging::RoomKind::Direct => {
                    segments.extend(["v2", "users", &room.chat, "messages"]);
                }
                mercury_gateway_core::messaging::RoomKind::Group => {
                    segments.extend(["v2", "groups", &room.chat, "messages"]);
                }
            }
        }
        let request = self
            .client
            .post(url)
            .header(header::AUTHORIZATION, format!("QQBot {token}"))
            .json(body);
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            response = request.send() => response.map_err(|_| ApiError::Network)?,
        };
        let status = response.status();
        if status.is_server_error() {
            return Err(ApiError::Uncertain);
        }
        let retry_after = retry_after(&response);
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(ApiError::Cancelled),
            text = response.text() => text.map_err(|_| ApiError::Network)?,
        };
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            if status.is_success() {
                ApiError::Uncertain
            } else {
                http_failure(status, retry_after)
            }
        })?;
        if let Some(code) = value["code"].as_i64().filter(|code| *code != 0) {
            return Err(code_failure(code, &value, retry_after));
        }
        if !status.is_success() {
            return Err(http_failure(status, retry_after));
        }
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

fn code_failure(code: i64, value: &Value, retry_after: Option<Duration>) -> ApiError {
    let message = value["message"]
        .as_str()
        .or_else(|| value["msg"].as_str())
        .unwrap_or("QQ Bot API error")
        .to_owned();
    match code {
        11244 | 11245 | 22009 => ApiError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        11241 | 11242 | 11243 => ApiError::Credentials,
        _ => ApiError::Rejected { code, message },
    }
}

#[tokio::test]
async fn refreshed_token_uses_seconds_and_expires_before_the_skew_window() {
    use crate::tests::{APP_ID, APP_SECRET, Fixture};
    let fixture = Fixture::start().await;
    let origin = Url::parse(&fixture.origin).unwrap();
    let api = Api::new(origin.clone(), origin, APP_ID.into(), APP_SECRET.into());
    let start = now();
    let token = api.token(&CancellationToken::new()).await.unwrap();
    assert_eq!(token, "fixture-token");
    let expires = api.token.lock().unwrap().as_ref().unwrap().1;
    assert!((start + 7_200_000..=now() + 7_200_000).contains(&expires));
    assert_eq!(
        api.cached_token(expires - 60_001).as_deref(),
        Some("fixture-token")
    );
    assert_eq!(api.cached_token(expires - 60_000), None);
    assert_eq!(api.cached_token(expires), None);
    let bot = api
        .bot_info(&token, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(bot.id.as_deref(), Some("bot-1"));
}

#[tokio::test]
async fn rejected_sends_cannot_confirm_delivery_even_with_a_message_id() {
    use axum::{Json, Router, routing::post};
    use mercury_gateway_core::messaging::{Room, RoomKind};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let app = Router::new().route(
        "/v2/users/user/messages",
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "7")],
                Json(json!({"id":"ignored"})),
            )
        }),
    );
    let app = app
        .route(
            "/v2/users/accepted/messages",
            post(|| async { Json(json!({"code":0,"id":"message-1"})) }),
        )
        .route(
            "/v2/users/rejected/messages",
            post(|| async { Json(json!({"code":11241,"id":"ignored"})) }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = Api::new(origin.clone(), origin, String::new(), String::new());
    let mut room = Room {
        kind: RoomKind::Direct,
        chat: "user".into(),
        thread: None,
    };
    let result = api
        .send_message("token", &room, &json!({}), &CancellationToken::new())
        .await;
    let cancel = CancellationToken::new();
    room.chat = "accepted".into();
    assert_eq!(
        api.send_message("token", &room, &json!({}), &cancel)
            .await
            .unwrap(),
        "message-1"
    );
    room.chat = "rejected".into();
    assert!(matches!(
        api.send_message("token", &room, &json!({}), &cancel).await,
        Err(ApiError::Credentials)
    ));
    task.abort();
    assert!(
        matches!(result,Err(ApiError::RateLimited{retry_after}) if retry_after==Duration::from_secs(7))
    );
}

#[test]
fn maps_qq_and_http_failures_to_retry_policy() {
    for code in [11244, 11245, 22009] {
        assert!(
            matches!(code_failure(code,&Value::Null,None),ApiError::RateLimited{retry_after} if retry_after==Duration::from_secs(1))
        );
    }
    for code in [11241, 11242, 11243] {
        assert!(matches!(
            code_failure(code, &Value::Null, None),
            ApiError::Credentials
        ));
    }
    assert!(matches!(
        http_failure(StatusCode::BAD_GATEWAY, None),
        ApiError::Retryable
    ));
    assert!(matches!(
        http_failure(StatusCode::BAD_REQUEST, None),
        ApiError::Rejected { code: 400, .. }
    ));
}
