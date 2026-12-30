//! Settings controls for the selected profile’s independent gateway owner.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use mercury_engine::Config;
use mercury_gateway::{
    client::{ClientOptions, GatewayClient},
    owner::{OwnerConnection, ensure_local},
};
use iced::{
    Alignment, Element, Fill, Font, Task,
    widget::{Space, button, column, container, row},
};
use serde_json::{Value, json};
use std::{fmt, path::PathBuf, time::Duration};

#[cfg(any(windows, test))]
pub(super) fn attach_cli_console(
    role: Option<&str>, action: Option<&std::ffi::OsStr>,
    [missing_output, missing_error]: [bool; 2], attach: impl FnOnce(),
) {
    let command = if role == Some("gateway") { action.and_then(std::ffi::OsStr::to_str) } else { role };
    if matches!(command, Some("status" | "drain" | "import-sessions" | "import-profile" | "-h" | "--help" | "-V" | "--version"))
        && missing_output && missing_error
    {
        attach();
    }
}

#[test]
fn gateway_control_attaches_only_when_neither_output_stream_was_inherited() {
    let attached = |role, action, output, error| {
        let mut attached = false;
        attach_cli_console(role, action, [output, error], || attached = true);
        attached
    };
    for command in ["status", "drain", "import-sessions", "import-profile", "-h", "--help", "-V", "--version", "run", "host"] {
        for (missing_output, missing_error) in [(true, true), (true, false), (false, true), (false, false)] {
            let expected = match command {
                "status" | "drain" | "import-sessions" | "import-profile" | "-h" | "--help" | "-V" | "--version" => missing_output && missing_error,
                _ => false,
            };
            assert_eq!(
                attached(Some("gateway"), Some(std::ffi::OsStr::new(command)), missing_output, missing_error),
                expected,
                "gateway {command} with missing output {missing_output} and missing error {missing_error}",
            );
        }
    }
    assert!(!attached(Some("gateway"), None, true, true));
    assert!(attached(Some("--version"), None, true, true));
    assert!(!attached(Some("--help"), None, false, true));
}

#[derive(Clone)]
pub enum Action {
    Start,
    Stop,
    Restart,
    Discover,
    CopyAddress,
    CopyToken,
    EnrollOwner,
    Enrolled(Result<(), String>),
    Started(u64, Result<Info, String>),
    Stopped(u64, bool, Result<(), String>),
    Discovered(u64, Result<Value, String>),
    Token(Result<String, String>),
}
impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
            Self::Discover => "Discover",
            Self::CopyAddress => "CopyAddress",
            Self::CopyToken => "CopyToken",
            Self::EnrollOwner => "EnrollOwner",
            Self::Enrolled(_) => "Enrolled",
            Self::Started(..) => "Started",
            Self::Stopped(..) => "Stopped",
            Self::Discovered(..) => "Discovered",
            Self::Token(_) => "Token([redacted])",
        })
    }
}
#[derive(Clone, Debug)]
pub struct Info {
    pub http_url: String,
    pub websocket_url: String,
    pub profile_root: PathBuf,
    owner: OwnerConnection,
}
pub struct State {
    generation: u64,
    info: Option<Info>,
    details: Option<Value>,
    error: Option<String>,
    notice: Option<String>,
    busy: bool,
    stopping: bool,
}
impl State {
    /// The running gateway's HTTP base URL, if it is up.
    pub fn http_url(&self) -> Option<&str> {
        self.info.as_ref().map(|i| i.http_url.as_str())
    }
}
impl Default for State {
    fn default() -> Self {
        Self {
            generation: 0,
            info: None,
            details: None,
            error: None,
            notice: None,
            busy: false,
            stopping: false,
        }
    }
}
impl State {
    pub fn update(
        &mut self,
        action: Action,
        profile_root: Option<PathBuf>,
        provider: Config,
    ) -> Task<Action> {
        match action {
            Action::Start if !self.busy && self.info.is_none() => {
                let Some(profile_root) = profile_root else {
                    self.error = Some(tr("Open a local profile before starting its gateway.").into());
                    return Task::none();
                };
                self.generation += 1;
                let request = self.generation;
                self.busy = true;
                self.stopping = false;
                self.error = None;
                return Task::perform(
                    async move {
                        let owner = ensure_local(&profile_root, &provider)
                            .await
                            .map_err(|error| format!("{error:#}"))?;
                        let info = Info {
                            websocket_url: format!(
                                "ws://{}/api/ws",
                                owner.origin.trim_start_matches("http://")
                            ),
                            http_url: owner.origin.clone(),
                            profile_root,
                            owner,
                        };
                        Ok(info)
                    },
                    move |result| Action::Started(request, result),
                );
            }
            Action::Stop | Action::Restart => {
                let restart = matches!(action, Action::Restart);
                self.generation += 1;
                let request = self.generation;
                let owner = self.info.as_ref().map(|i| i.owner.clone());
                self.busy = true;
                self.stopping = true;
                self.error = None;
                return Task::perform(
                    async move {
                        if let Some(owner) = owner {
                            owner.stop().await.map_err(|error| format!("{error:#}"))
                        } else {
                            Ok(())
                        }
                    },
                    move |result| Action::Stopped(request, restart, result),
                );
            }
            Action::Started(request, result) if request == self.generation => {
                self.busy = false;
                self.stopping = false;
                match result {
                    Ok(info) => {
                        self.info = Some(info);
                        self.details = None;
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Action::Stopped(request, restart, result) if request == self.generation => {
                self.busy = false;
                self.stopping = false;
                if result.is_ok() {
                    self.info = None;
                    self.details = None;
                }
                match result {
                    Ok(()) if restart => return Task::done(Action::Start),
                    Ok(()) => {}
                    Err(error) => self.error = Some(error),
                }
            }
            Action::Discover if !self.busy && self.info.is_some() => {
                self.generation += 1;
                let request = self.generation;
                let owner = self.info.as_ref().map(|i| i.owner.clone());
                self.busy = true;
                self.error = None;
                self.notice = None;
                return Task::perform(
                    async move {
                        let owner = owner.ok_or_else(|| tr("No gateway connection.").to_owned())?;
                        let client = GatewayClient::new(ClientOptions {
                            connect_timeout: Duration::from_secs(5),
                            request_timeout: Duration::from_secs(10),
                            ..ClientOptions::default()
                        });
                        let result = async {
                            owner
                                .connect(&client)
                                .await
                                .map_err(|error| error.to_string())?;
                            let methods = client
                                .request("rpc.discover", json!({}))
                                .await
                                .map_err(|error| error.to_string())?;
                            let runtime = client
                                .request("runtime.describe", json!({}))
                                .await
                                .map_err(|error| error.to_string())?;
                            Ok(json!({"runtime":runtime,"discovery":methods}))
                        }
                        .await;
                        client.close();
                        result
                    },
                    move |result| Action::Discovered(request, result),
                );
            }
            Action::Discovered(request, result) if request == self.generation => {
                self.busy = false;
                match result {
                    Ok(details) => self.details = Some(details),
                    Err(error) => self.error = Some(error),
                }
            }
            Action::CopyAddress => {
                if let Some(info) = &self.info {
                    return iced::clipboard::write(info.websocket_url.clone());
                }
            }
            Action::EnrollOwner if self.info.is_some() && !self.busy => {
                let info = self.info.as_ref().unwrap().clone();
                self.busy = true;
                self.error = None;
                self.notice = None;
                return Task::perform(async move {
                    let token = info.owner.local_token().await.map_err(|e| format!("{e:#}"))?;
                    check_owner_enrollment(&info.http_url, &token).await?;
                    super::gateway_oauth::mercury_sign_in(info.profile_root, info.http_url, Some(token), true).await
                }, Action::Enrolled);
            }
            Action::Enrolled(result) => {
                self.busy = false;
                match result { Ok(()) => self.notice = Some(tr("Google owner enrolled.").into()), Err(error) => self.error = Some(error) }
            }
            Action::CopyToken if self.info.is_some() => {
                let owner = self.info.as_ref().map(|i| i.owner.clone());
                return Task::perform(
                    async move {
                        let owner = owner.ok_or_else(|| tr("No gateway connection.").to_owned())?;
                        owner.local_token().await.map_err(|e| format!("{e:#}"))
                    },
                    Action::Token,
                );
            }
            Action::Token(result) => match result {
                Ok(token) => return iced::clipboard::write(token),
                Err(error) => self.error = Some(error),
            },
            _ => {}
        }
        Task::none()
    }
}


async fn check_owner_enrollment(http_url: &str, token: &str) -> Result<(), String> {
    let response = super::gateway_oauth::client()?
        .get(format!("{http_url}/api/status"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| mercury_engine::redacted_request_error("Could not check owner enrollment", e.without_url(), &[token]).to_string())?;
    if !response.status().is_success() {
        return Err(crate::tr_format!(
            "Could not check owner enrollment ({}).",
            "无法检查所有者注册状态（{}）。",
            "無法檢查擁有者註冊狀態（{}）。",
            response.status()
        ));
    }
    let status: Value = response
        .json()
        .await
        .map_err(|e| mercury_engine::redacted_request_error("Invalid owner enrollment response", e.without_url(), &[token]).to_string())?;
    if status["oauth_owner_enrolled"] == true {
        return Err(tr("An OAuth owner is already enrolled.").into());
    }
    Ok(())
}

pub(super) async fn catalog_request(
    profile_root: PathBuf,
    provider: Config,
    method: &'static str,
    params: Value,
) -> Result<Value, String> {
    let owner = ensure_local(&profile_root, &provider)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let client = GatewayClient::new(ClientOptions {
        connect_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(30),
        ..ClientOptions::default()
    });
    let result = async {
        owner
            .connect(&client)
            .await
            .map_err(|error| error.to_string())?;
        client
            .request(method, params)
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    client.close();
    result
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let gateway = &app.local_gateway;
    let state = if gateway.busy {
        if gateway.stopping {
            tr("Stopping")
        } else if gateway.info.is_some() {
            tr("Checking")
        } else {
            tr("Starting")
        }
    } else if gateway.info.is_some() {
        tr("Running")
    } else {
        tr("Disconnected")
    };
    let mut content = column![
        row![
            ui::icon("home", 16, p.muted),
            column![
                text(tr("Local")).size(14),
                text(tr("This computer")).size(11).color(p.muted)
            ]
            .spacing(3)
            .width(Fill),
            text(state).size(12).color(if gateway.info.is_some() {
                p.accent
            } else {
                p.muted
            })
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    ]
    .spacing(10)
    .max_width(720);
    let mut controls = row![].spacing(7);
    let managed = gateway.info.as_ref().is_some_and(|i| i.owner.is_native());
    if gateway.info.is_some() {
        controls = controls.push(button(text(tr("Enroll Google owner")).size(12)).on_press_maybe((!gateway.busy).then_some(Message::LocalGateway(Action::EnrollOwner))).padding([6, 12]));
        controls = controls.push(
            button(text(tr("Stop")).size(12))
                .on_press_maybe(
                    (managed && !gateway.busy).then_some(Message::LocalGateway(Action::Stop)),
                )
                .padding([6, 12])
                .style(button::secondary),
        );
        controls = controls.push(
            button(text(tr("Restart gateway")).size(12))
                .on_press_maybe(
                    (managed && !gateway.busy).then_some(Message::LocalGateway(Action::Restart)),
                )
                .padding([6, 12])
                .style(button::secondary),
        );
        controls = controls.push(
            button(text(tr("Check connection")).size(12))
                .on_press_maybe((!gateway.busy).then_some(Message::LocalGateway(Action::Discover)))
                .padding([6, 12])
                .style(button::secondary),
        );
    } else {
        controls = controls.push(
            button(
                text(if gateway.busy {
                    tr("Connecting...")
                } else {
                    tr("Connect or start")
                })
                .size(12),
            )
            .on_press_maybe((!gateway.busy).then_some(Message::LocalGateway(Action::Start)))
            .padding([6, 12]),
        );
    }
    content = content.push(controls);
    if let Some(notice) = &gateway.notice { content = content.push(text(notice).size(12).color(p.accent)); }
    if let Some(error) = &gateway.error {
        content = content.push(
            text(error)
                .size(12)
                .color(iced::Color::from_rgb8(207, 34, 46)),
        );
    }
    if let Some(info) = &gateway.info {
        content = content
            .push(Space::new().height(12))
            .push(text(tr("Connection details")).size(13))
            .push(detail(tr("Address"), &info.http_url, app.dark))
            .push(detail("WebSocket", &info.websocket_url, app.dark))
            .push(detail(
                tr("Profile"),
                &info.profile_root.to_string_lossy(),
                app.dark,
            ))
            .push(detail(tr("Access"), tr("Only this computer"), app.dark))
            .push(
                row![
                    button(text(tr("Copy WebSocket address")).size(12))
                        .on_press(Message::LocalGateway(Action::CopyAddress))
                        .style(button::text),
                    button(text(tr("Copy authentication token")).size(12))
                        .on_press_maybe(managed.then_some(Message::LocalGateway(Action::CopyToken)))
                        .style(button::text)
                ]
                .spacing(12),
            );
    } else if let Some(library) = &app.library {
        content = content.push(detail(
            tr("Profile"),
            &library.root().to_string_lossy(),
            app.dark,
        ));
    }
    if let Some(details) = &gateway.details {
        let formatted =
            serde_json::to_string_pretty(details).unwrap_or_else(|_| details.to_string());
        content = content
            .push(Space::new().height(10))
            .push(text(tr("Local gateway details")).size(13))
            .push(text(formatted).size(11).font(Font::MONOSPACE));
    }
    // Embedded in Settings › Gateways (connections.rs), which owns the page scroll.
    container(content).width(Fill).into()
}
fn detail<'a>(label: &'a str, value: &str, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    row![
        text(label).size(12).color(p.muted).width(100),
        text(value.to_owned()).size(12)
    ]
    .spacing(12)
    .into()
}

#[cfg(test)]
mod enrollment_tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    #[tokio::test]
    async fn owner_enrollment_status_check_bypasses_proxies_and_redacts_token() {
        if let Some(target) = std::env::var_os("MERCURY_NO_PROXY_TARGET") {
            let target = target.to_string_lossy().into_owned();
            check_owner_enrollment(&target, "local-owner-bearer-555").await.unwrap();
            let enrolled = check_owner_enrollment(&target, "local-owner-bearer-555").await.unwrap_err();
            assert_eq!(enrolled, tr("An OAuth owner is already enrolled."));
            let err = check_owner_enrollment("http://127.0.0.1:1/local-owner-bearer-555", "local-owner-bearer-555")
                .await
                .unwrap_err();
            assert!(err.contains("Could not check owner enrollment"), "{err}");
            assert!(!err.contains("local-owner-bearer-555"), "{err}");
            return;
        }

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_clone = direct_hits.clone();
        let app = Router::new().route(
            "/api/status",
            get(move |headers: axum::http::HeaderMap| {
                let hits = direct_hits_clone.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer local-owner-bearer-555");
                    let enrolled = hits.fetch_add(1, Ordering::SeqCst) > 0;
                    Json(json!({"oauth_owner_enrolled": enrolled}))
                }
            }),
        );
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_base = format!("http://{}", target_listener.local_addr().unwrap());
        let target_server = tokio::spawn(async move { axum::serve(target_listener, app).await.unwrap() });

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_clone = proxy_hits.clone();
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let proxy_server = tokio::spawn(async move {
            while let Ok((_stream, _)) = proxy_listener.accept().await {
                proxy_hits_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let result = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "local_gateway::enrollment_tests::owner_enrollment_status_check_bypasses_proxies_and_redacts_token",
            ])
            .env("MERCURY_NO_PROXY_TARGET", &target_base)
            .env("HTTP_PROXY", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .await
            .unwrap();

        target_server.abort();
        proxy_server.abort();

        assert!(
            result.status.success(),
            "child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(direct_hits.load(Ordering::SeqCst), 2);
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);
    }
}
