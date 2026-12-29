//! Native manual Telegram setup, adapted from the stock desktop Messaging
//! master/detail route and AllowlistField. Only the implemented adapter is listed.
use crate::i18n::tr;
mod store;
mod telegram;

use crate::appearance::text;
use mercury_library::Library;
use iced::{
    Alignment, Border, Color, Element, Fill, Font, Length, Padding, Task,
    widget::{Space, button, column, container, row, rule, scrollable, svg, text_input},
};
use std::{collections::BTreeMap, fmt, sync::Arc, time::Duration};
use mercury_gateway::client::{ClientOptions, GatewayClient};
use serde_json::{Value, json};
use store::{Inbox, Settings, Store};
pub(super) use telegram::Incoming;
use telegram::{Error, ErrorKind, Identity, Token};
use tokio_util::sync::CancellationToken;

type GatewayProfile = (std::path::PathBuf, mercury_engine::Config);

async fn gateway_call(endpoint: GatewayProfile, method: &str, params: Value) -> Result<Value, String> {
    let client = GatewayClient::new(ClientOptions {
        connect_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(50),
        ..ClientOptions::default()
    });
    let result = async {
        let owner = mercury_gateway::owner::ensure_local(&endpoint.0, &endpoint.1).await.map_err(|e| e.to_string())?;
        owner.connect(&client).await.map_err(|e| e.to_string())?;
        client.request(method, params).await.map_err(|error| error.to_string())
    }.await;
    client.close();
    result
}

#[derive(Clone)]
pub(super) struct Loaded {
    settings: Option<Settings>,
    inbox: Option<Arc<Inbox>>,
}
#[derive(Clone)]
pub(super) struct Ready {
    identity: Identity,
    inbox: Arc<Inbox>,
}
#[derive(Clone)]
pub(super) struct Received {
    inbox: Arc<Inbox>,
    messages: Vec<Incoming>,
    ignored: usize,
}

#[derive(Clone)]
pub(super) enum Message {
    Search(String),
    Reload,
    SelectTelegram,
    Token(String),
    Allowed(usize, String),
    AddAllowed,
    RemoveAllowed(usize),
    CpaOperators(String),
    Save,
    ClearToken,
    Loaded(u64, Result<Arc<Loaded>, String>),
    Saved(u64, Result<Arc<Settings>, String>),
    Connect,
    Disconnect,
    Connected(u64, Result<Arc<Ready>, String>),
    Disconnected(u64, Result<(), String>),
    Polled(u64, Result<Arc<Received>, Error>),
    SelectUser(i64),
    Reply(String),
    Send,
    Sent(u64, Result<Arc<Inbox>, String>),
    OpenLink(String),
    Platform(super::platforms::Action),
}
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Search(_) => "SearchMessaging",
            Self::Reload => "ReloadMessaging",
            Self::SelectTelegram => "SelectTelegram", Self::Platform(_) => "MessagingPlatform([redacted])",
            Self::Token(_) => "TelegramToken([redacted])",
            Self::Allowed(..) | Self::AddAllowed | Self::RemoveAllowed(_) => "TelegramAllowlist",
            Self::CpaOperators(_) => "TelegramCpaOperators",
            Self::Save => "SaveTelegram",
            Self::ClearToken => "ClearTelegramToken",
            Self::Loaded(..) => "TelegramSettingsLoaded",
            Self::Saved(..) => "TelegramSettingsSaved",
            Self::Connect => "ConnectTelegram",
            Self::Disconnect => "DisconnectTelegram",
            Self::Connected(..) => "TelegramConnected",
            Self::Disconnected(..) => "TelegramDisconnected",
            Self::Polled(..) => "TelegramUpdates",
            Self::SelectUser(_) => "SelectTelegramConversation",
            Self::Reply(_) => "TelegramReply",
            Self::Send => "SendTelegramReply",
            Self::Sent(..) => "TelegramReplySent",
            Self::OpenLink(_) => "OpenMessagingGuide",
        })
    }
}
pub(super) enum Effect {
    Incoming(Incoming),
    OpenLink(String),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Status {
    #[default]
    NeedsSetup,
    Disabled,
    Connecting,
    Connected,
    Retrying,
}
impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::NeedsSetup => tr("Needs setup"),
            Self::Disabled => tr("Disabled"),
            Self::Connecting => tr("Connecting"),
            Self::Connected => tr("Connected"),
            Self::Retrying => tr("Retrying"),
        }
    }
}

pub(super) struct Messaging {
    pub platforms: super::platforms::State,
    store: Option<Store>,
    loaded: bool,
    saved: Option<Settings>,
    inbox: Option<Arc<Inbox>>,
    query: String,
    token: String,
    allowed: Vec<String>,
    cpa_operators: String,
    dirty: bool,
    saving: bool,
    status: Status,
    bot: Option<Identity>,
    cancel: Option<CancellationToken>,
    generation: u64,
    selected_user: Option<i64>,
    reply: String,
    sending: bool,
    error: Option<String>,
    note: Option<String>,
    ignored: usize,
}
impl Default for Messaging {
    fn default() -> Self {
        Self {
            platforms: super::platforms::State::default(),
            store: None,
            loaded: false,
            saved: None,
            inbox: None,
            query: String::new(),
            token: String::new(),
            allowed: vec![String::new()],
            cpa_operators: String::new(),
            dirty: false,
            saving: false,
            status: Status::NeedsSetup,
            bot: None,
            cancel: None,
            generation: 0,
            selected_user: None,
            reply: String::new(),
            sending: false,
            error: None,
            note: None,
            ignored: 0,
        }
    }
}
#[tokio::test]
async fn startup_search_keeps_the_query_and_loads_settings() {
    let home = tempfile::tempdir().unwrap();
    let library = Library::open(home.path()).unwrap();
    let mut messaging = Messaging::default();
    let (task, _) = messaging.update(Message::Search("qqbot".into()), Some(library), None);
    assert_eq!(messaging.query, "qqbot");
    assert_eq!(task.units(), 1);
}

impl Drop for Messaging {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl Messaging {
    pub(super) fn load(&mut self, library: Option<Library>) -> Task<Message> {
        if self.loaded || self.store.is_some() {
            return Task::none();
        }
        let Some(library) = library else {
            self.error = Some(tr("Chat library is unavailable").into());
            return Task::none();
        };
        self.platforms.load(library.root());
        let store = Store::new(library.root());
        self.store = Some(store.clone());
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let settings = Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let settings = store.load_settings()?;
                    let inbox = settings
                        .as_ref()
                        .and_then(|settings| settings.bot.as_ref())
                        .map(|bot| store.load_inbox(bot))
                        .transpose()?;
                    Ok(Arc::new(Loaded { settings, inbox }))
                })
                .await
                .map_err(|_| tr("Could not load native Telegram settings").to_owned())
                .and_then(|result| result)
            },
            move |result| Message::Loaded(generation, result),
        );
        Task::batch([settings, self.platforms.check_package()])
    }
    pub(super) fn shutdown(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        self.sending = false;
        self.status = if self.saved.as_ref().is_some_and(|settings| settings.token.is_some()) {
            if self.saved.as_ref().is_some_and(|settings| settings.enabled) { Status::Connected } else { Status::Disabled }
        } else {
            Status::NeedsSetup
        };
    }
    fn apply_settings(&mut self, settings: Settings) {
        self.shutdown();
        if self
            .selected_user
            .is_some_and(|user| !settings.allowed.contains(&user))
        {
            self.selected_user = None;
            self.reply.clear();
        }
        self.allowed = settings.allowed.iter().map(i64::to_string).collect();
        self.cpa_operators = settings.cpa_operators.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
        if self.allowed.is_empty() {
            self.allowed.push(String::new());
        }
        self.bot = settings.bot.clone();
        if self
            .inbox
            .as_ref()
            .is_some_and(|inbox| Some(inbox.bot.id) != self.bot.as_ref().map(|bot| bot.id))
        {
            self.inbox = None;
            self.selected_user = None;
        }
        self.saved = Some(settings);
        self.token.clear();
        self.dirty = false;
        self.saving = false;
        self.error = None;
        self.status = if self.saved.as_ref().is_some_and(|settings| settings.token.is_some()) {
            if self.saved.as_ref().is_some_and(|settings| settings.enabled) { Status::Connected } else { Status::Disabled }
        } else {
            Status::NeedsSetup
        };
    }
    fn apply_inbox(&mut self, inbox: Arc<Inbox>) {
        if self.inbox.as_ref().is_none_or(|current| {
            current.bot.id != inbox.bot.id || inbox.revision >= current.revision
        }) {
            self.inbox = Some(inbox);
        }
        if self.selected_user.is_none() {
            self.selected_user = self.inbox.as_ref().and_then(|inbox| {
                inbox
                    .messages
                    .iter()
                    .rev()
                    .find(|message| {
                        self.saved
                            .as_ref()
                            .is_some_and(|settings| settings.allowed.contains(&message.user_id))
                    })
                    .map(|message| message.user_id)
            });
        }
    }
    fn poll(&self, delay: Duration, gateway: Option<GatewayProfile>) -> Task<Message> {
        let (Some(bot), Some(store), Some(cancel)) = (self.bot.clone(), self.store.clone(), self.cancel.clone()) else {
            return Task::none();
        };
        let generation = self.generation;
        Task::perform(async move {
            if !delay.is_zero() {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::invalid(tr("Telegram inbox refresh stopped"))),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            let Some(endpoint) = gateway else {
                return Err(Error { kind: ErrorKind::Retryable, message: tr("Start the local profile gateway to refresh Telegram.").into(), retry_after: Some(3) });
            };
            let status = gateway_call(endpoint, "telegram.status", json!({})).await
                .map_err(|message| Error { kind: ErrorKind::Retryable, message, retry_after: Some(3) })?;
            if status["enabled"].as_bool() != Some(true) {
                return Err(Error { kind: ErrorKind::Cancelled, message: tr("Telegram is disabled").into(), retry_after: None });
            }
            if status["connected"].as_bool() != Some(true) {
                return Err(Error { kind: ErrorKind::Retryable, message: tr("Telegram gateway is reconnecting.").into(), retry_after: Some(3) });
            }
            let inbox = tokio::task::spawn_blocking(move || {
                let settings = store.load_settings()?.ok_or_else(|| tr("Telegram setup was removed").to_owned())?;
                if !settings.enabled || settings.bot.as_ref().map(|saved| saved.id) != Some(bot.id) {
                    return Err(tr("Telegram is disabled").to_owned());
                }
                store.load_inbox(&bot)
            })
            .await
            .map_err(|_| Error::invalid(tr("Could not refresh the native Telegram inbox")))?
            .map_err(Error::invalid)?;
            Ok(Arc::new(Received { inbox, messages: vec![], ignored: 0 }))
        }, move |result| Message::Polled(generation, result))
    }
    pub(super) fn update(
        &mut self,
        message: Message,
        library: Option<Library>,
        gateway: Option<GatewayProfile>,
    ) -> (Task<Message>, Vec<Effect>) {
        let mut startup = Task::none();
        if self.store.is_none() && !matches!(message, Message::Loaded(..)) {
            startup = self.load(library.clone());
            if !matches!(message, Message::Search(_) | Message::SelectTelegram | Message::Platform(_)) {
                return (startup, vec![]);
            }
        }
        match message {
            Message::Reload if !self.saving => {
                self.shutdown();
                self.store = None;
                self.loaded = false;
                self.saved = None;
                self.inbox = None;
                self.bot = None;
                self.selected_user = None;
                self.reply.clear();
                self.token.clear();
                self.allowed = vec![String::new()];
                self.cpa_operators.clear();
                self.dirty = false;
                return (self.load(library), vec![]);
            }
            Message::Search(query) => self.query = query,
            Message::SelectTelegram => self.platforms.deselect(),
            Message::Platform(action) => return (Task::batch([startup, self.platforms.update(action)]), vec![]),
            Message::Token(token) if !self.saving => {
                self.token = token;
                self.dirty = true;
                self.note = None;
            }
            Message::Allowed(index, value) if !self.saving => {
                if index < self.allowed.len() {
                    let values: Vec<_> = value
                        .split([',', '\n'])
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if values.len() > 1 {
                        self.allowed.splice(index..=index, values);
                    } else {
                        self.allowed[index] = value;
                    }
                    self.dirty = true;
                    self.note = None;
                }
            }
            Message::CpaOperators(value) if !self.saving => {
                self.cpa_operators = value;
                self.dirty = true;
                self.note = None;
            }
            Message::AddAllowed if !self.saving => self.allowed.push(String::new()),
            Message::RemoveAllowed(index) if !self.saving => {
                if index < self.allowed.len() {
                    if self.allowed.len() == 1 {
                        self.allowed[0].clear();
                    } else {
                        self.allowed.remove(index);
                    }
                    self.dirty = true;
                }
            }
            Message::Loaded(generation, result) if generation == self.generation => {
                self.loaded = true;
                match result {
                    Ok(loaded) => {
                        self.inbox = loaded.inbox.clone();
                        if let Some(settings) = &loaded.settings {
                            self.apply_settings(settings.clone());
                        }
                        self.apply_inbox_if_present();
                        if self.saved.as_ref().is_some_and(|settings| settings.enabled) {
                            self.cancel = Some(CancellationToken::new());
                            self.status = Status::Connected;
                            return (self.poll(Duration::ZERO, gateway.clone()), vec![]);
                        }
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Message::Save if !self.saving => {
                let token = if self.token.trim().is_empty() {
                    self.saved
                        .as_ref()
                        .and_then(|settings| settings.token.clone())
                        .ok_or_else(|| Error::invalid(tr("Paste a Telegram bot token first")))
                } else {
                    Token::parse(&self.token)
                };
                let allowed = telegram::parse_allowlist(&self.allowed);
                let (token, allowed) = match (token, allowed) {
                    (Ok(token), Ok(allowed)) => (token, allowed),
                    (Err(error), _) | (_, Err(error)) => {
                        self.error = Some(error.to_string());
                        return (Task::none(), vec![]);
                    }
                };
                let Some(store) = self.store.clone() else {
                    return (Task::none(), vec![]);
                };
                let cpa_operators = if self.cpa_operators.trim().is_empty() {
                    Default::default()
                } else {
                    match telegram::parse_allowlist(std::slice::from_ref(&self.cpa_operators)) {
                        Ok(ids) if ids.is_subset(&allowed) => ids,
                        _ => {
                            self.error = Some(tr("Enter allowed Telegram user IDs for CLIProxyAPI operators.").into());
                            return (Task::none(), vec![]);
                        }
                    }
                };
                let mut settings = Settings {
                    version: 1,
                    token: Some(token),
                    allowed,
                    bot: if self.token.trim().is_empty() { self.bot.clone() } else { None },
                    enabled: false,
                    agent_replies: false,
                    cpa_operators,
                };
                self.shutdown();
                self.saving = true;
                self.error = None;
                let generation = self.generation;
                return (
                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                settings.agent_replies = store.load_settings()?.is_some_and(|saved| saved.agent_replies);
                                store.save_settings(&settings)?;
                                Ok(Arc::new(settings))
                            })
                            .await
                            .map_err(|_| tr("Could not save Telegram setup").to_owned())
                            .and_then(|result| result)
                        },
                        move |result| Message::Saved(generation, result),
                    ),
                    vec![],
                );
            }
            Message::ClearToken if !self.saving => {
                self.shutdown();
                let generation = self.generation;
                self.saving = true;
                let Some(store) = self.store.clone() else {
                    return (Task::none(), vec![]);
                };
                return (
                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                store
                                    .clear_token()?
                                    .map(Arc::new)
                                    .ok_or_else(|| tr("No saved Telegram credential").to_owned())
                            })
                            .await
                            .map_err(|_| tr("Could not clear Telegram credential").to_owned())
                            .and_then(|result| result)
                        },
                        move |result| Message::Saved(generation, result),
                    ),
                    vec![],
                );
            }
            Message::Saved(generation, result) if generation == self.generation => {
                self.saving = false;
                match result {
                    Ok(settings) => {
                        self.apply_settings((*settings).clone());
                        self.note =
                            Some(tr("Telegram setup saved. Enable Telegram to connect.").into());
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Message::Connect
                if !self.saving && !matches!(self.status, Status::Connecting | Status::Connected | Status::Retrying) =>
            {
                if self.dirty {
                    self.error = Some(tr("Save changes before enabling Telegram.").into());
                    return (Task::none(), vec![]);
                }
                let Some(settings) = self.saved.clone() else {
                    self.error = Some(tr("Save the bot token and allowlist first.").into());
                    return (Task::none(), vec![]);
                };
                if settings.token.is_none() || settings.allowed.is_empty() {
                    self.error = Some(tr("Save a bot token and non-empty allowlist before connecting.").into());
                    return (Task::none(), vec![]);
                }
                let Some(endpoint) = gateway else {
                    self.error = Some(tr("Start the local profile gateway before enabling Telegram.").into());
                    return (Task::none(), vec![]);
                };
                let Some(store) = self.store.clone() else { return (Task::none(), vec![]); };
                self.shutdown();
                let generation = self.generation;
                let cancel = CancellationToken::new();
                self.cancel = Some(cancel);
                self.status = Status::Connecting;
                self.error = None;
                self.note = None;
                return (
                    Task::perform(async move {
                        let value = gateway_call(endpoint, "telegram.connect", json!({})).await?;
                        let identity: Identity = serde_json::from_value(value["bot"].clone())
                            .map_err(|_| tr("The gateway returned an invalid Telegram identity").to_owned())?;
                        let bot = identity.clone();
                        let inbox = tokio::task::spawn_blocking(move || store.load_inbox(&bot))
                            .await.map_err(|_| tr("Could not load the native Telegram inbox").to_owned())??;
                        Ok(Arc::new(Ready { identity, inbox }))
                    }, move |result| Message::Connected(generation, result)),
                    vec![],
                );
            }
            Message::Disconnect => {
                self.shutdown();
                self.status = if self.saved.as_ref().is_some_and(|s| s.token.is_some()) { Status::Disabled } else { Status::NeedsSetup };
                self.sending = false;
                let generation = self.generation;
                let store = self.store.clone();
                return (
                    Task::perform(async move {
                        let remote = match gateway {
                            Some(endpoint) => gateway_call(endpoint, "telegram.disconnect", json!({})).await.map(|_| ()),
                            None => Ok(()),
                        };
                        if let Some(store) = store {
                            tokio::task::spawn_blocking(move || store.set_disabled())
                                .await.map_err(|_| tr("Could not persist Telegram disconnect state").to_owned())??;
                        }
                        remote
                    }, move |result| Message::Disconnected(generation, result)),
                    vec![],
                );
            }
            Message::Connected(generation, result) if generation == self.generation => match result
            {
                Ok(ready) => {
                    self.bot = Some(ready.identity.clone());
                    self.apply_inbox(ready.inbox.clone());
                    self.status = Status::Connected;
                    return (self.poll(Duration::ZERO, gateway.clone()), vec![]);
                }
                Err(error) => {
                    self.shutdown();
                    self.error = Some(error);
                }
            },
            Message::Disconnected(generation, result) if generation == self.generation => {
                match result {
                    Ok(()) => self.note = Some(tr("Telegram disabled").into()),
                    Err(error) => { self.error = Some(error); self.note = Some(tr("Telegram was disabled locally.").into()); }
                }
            }
            Message::Polled(generation, result) if generation == self.generation => match result {
                Ok(received) => {
                    self.status = Status::Connected;
                    self.error = None;
                    self.ignored = self.ignored.saturating_add(received.ignored);
                    self.apply_inbox(received.inbox.clone());
                    let effects = received
                        .messages
                        .iter()
                        .cloned()
                        .map(Effect::Incoming)
                        .collect();
                    return (self.poll(Duration::from_secs(2), gateway.clone()), effects);
                }
                Err(error) if error.kind == ErrorKind::Cancelled => {
                    self.status = if self.saved.as_ref().is_some_and(|s| s.token.is_some()) { Status::Disabled } else { Status::NeedsSetup };
                    self.error = None;
                }
                Err(error) if error.kind == ErrorKind::Retryable => {
                    self.status = Status::Retrying;
                    self.error = Some(error.message);
                    return (
                        self.poll(Duration::from_secs(
                            error.retry_after.unwrap_or(3).clamp(1, 60),
                        ), gateway.clone()),
                        vec![],
                    );
                }
                Err(error) => {
                    self.shutdown();
                    self.error = Some(error.message);
                }
            },
            Message::SelectUser(user) => {
                if self
                    .saved
                    .as_ref()
                    .is_some_and(|settings| settings.allowed.contains(&user))
                {
                    self.selected_user = Some(user);
                    self.reply.clear();
                }
            }
            Message::Reply(reply) if !self.sending => self.reply = reply,
            Message::Send if !self.sending && !self.saving && self.status == Status::Connected => {
                let (Some(bot), Some(store), Some(user)) = (self.bot.clone(), self.store.clone(), self.selected_user) else {
                    return (Task::none(), vec![]);
                };
                let Some(endpoint) = gateway else {
                    self.error = Some(tr("Start the local profile gateway before replying.").into());
                    return (Task::none(), vec![]);
                };
                let text = self.reply.trim().to_owned();
                if text.is_empty() || telegram::text_units(&text) > telegram::MAX_TEXT_UNITS {
                    self.error = Some(tr("Enter a reply of 1–4096 characters.").into());
                    return (Task::none(), vec![]);
                }
                self.sending = true;
                self.error = None;
                let generation = self.generation;
                return (
                    Task::perform(async move {
                        gateway_call(endpoint, "telegram.send", json!({"user_id":user,"text":text})).await?;
                        tokio::task::spawn_blocking(move || store.load_inbox(&bot))
                            .await.map_err(|_| tr("Reply delivered, but the native inbox could not be refreshed").to_owned())?
                    }, move |result| Message::Sent(generation, result)),
                    vec![],
                );
            }
            Message::Sent(generation, result) if generation == self.generation => {
                self.sending = false;
                match result {
                    Ok(inbox) => {
                        self.apply_inbox(inbox);
                        self.reply.clear();
                        self.note = Some(tr("Reply sent").into());
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Message::OpenLink(url) => return (Task::none(), vec![Effect::OpenLink(url)]),
            _ => {}
        }
        (startup, vec![])
    }
    fn apply_inbox_if_present(&mut self) {
        if let Some(inbox) = self.inbox.clone() {
            self.apply_inbox(inbox);
        }
    }

    pub(super) fn view(&self, dark: bool) -> Element<'_, Message> {
        let p = super::ui::palette(dark);
        let search = row![
            super::ui::icon("search", 14, p.muted),
            text_input(tr("Search messaging..."), &self.query)
                .on_input(Message::Search)
                .size(13)
                .padding([5, 0])
                .style(move |theme, status| {
                    let mut style = text_input::default(theme, status);
                    style.background = Color::TRANSPARENT.into();
                    style.border.width = 0.0;
                    style.value = p.foreground;
                    style.placeholder = p.muted;
                    style
                })
                .width(Fill),
            button(super::ui::icon("refresh", 14, p.muted))
                .on_press_maybe((!self.saving).then_some(Message::Reload))
                .padding(5)
                .style(button::text)
        ]
        .spacing(7)
        .align_y(Alignment::Center);
        let header = container(search).padding(Padding {
            top: 8.0,
            right: 12.0,
            bottom: 8.0,
            left: 12.0,
        });
        let matched = self.query.trim().is_empty()
            || format!("telegram bot {}", self.status.label())
                .to_lowercase()
                .contains(&self.query.trim().to_lowercase());
        let status_color = if self.status == Status::Connected { p.accent } else { p.muted };
        let mut list = column![].spacing(2);
        if matched {
            list = list.push(super::platforms::rail_row(telegram_icon(20).into(), "Telegram", self.status == Status::Connected,
                self.platforms.selected.is_none(), Message::SelectTelegram, p));
        }
        for row in super::platforms::rail_rows(&self.platforms, &self.query, p) { list = list.push(row); }
        let rail = container(scrollable(container(list).padding(Padding { right: 12.0, ..Padding::ZERO })))
            .padding(8)
            .width(272)
            .height(Fill);
        let mut detail = column![
            row![
                telegram_icon(24),
                text("Telegram").size(15).font(semibold()),
                container(text(self.status.label()).size(11).color(status_color))
                    .padding([3, 7])
                    .style(move |_| container::Style {
                        background: Some(p.card.into()),
                        border: Border {
                            radius: 6.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
            ]
            .spacing(10)
            .align_y(Alignment::Center),
            text(tr("Connect your Telegram bot for private messages from allowed users."))
                .size(12)
                .color(p.muted),
        ]
        .spacing(14);
        if let Some(error) = &self.error {
            detail = detail.push(text(error).size(12).style(|theme: &iced::Theme| {
                iced::widget::text::Style {
                    color: Some(theme.palette().danger),
                }
            }));
        }
        if let Some(note) = &self.note {
            detail = detail.push(text(note).size(12).color(p.muted));
        }
        if let Some(bot) = &self.bot {
            detail = detail.push(
                text(if bot.username.is_empty() {
                    bot.name.clone()
                } else {
                    format!("@{}", bot.username)
                })
                .size(12)
                .color(p.muted),
            );
        }
        detail = detail.push(section(tr("GET YOUR CREDENTIALS"), p.muted));
        detail = detail.push(
            text(tr("Create a bot with @BotFather, then paste the token it gives you."))
                .size(12)
                .color(p.muted),
        );
        detail = detail.push(
            button(
                row![
                    text(tr("Open setup guide")).size(12),
                    super::ui::icon("link-external", 12, p.muted)
                ]
                .spacing(6),
            )
            .on_press(Message::OpenLink("https://t.me/BotFather".into()))
            .padding([3, 0])
            .style(button::text),
        );
        detail = detail.push(section(tr("REQUIRED"), p.muted));
        let has_token = self
            .saved
            .as_ref()
            .is_some_and(|settings| settings.token.is_some());
        let token_field = text_input(
            if has_token {
                tr("Replace current value")
            } else {
                tr("Paste Telegram bot token")
            },
            &self.token,
        )
        .secure(true)
        .on_input(Message::Token)
        .padding(9)
        .size(13)
        .width(Fill);
        let mut token_controls = column![token_field].spacing(6);
        if has_token {
            token_controls = token_controls.push(row![
                text(tr("Credentials set")).size(11).color(p.muted),
                Space::new().width(Fill),
                button(text(tr("Clear")).size(11))
                    .on_press_maybe((!self.saving).then_some(Message::ClearToken))
                    .padding([2, 4])
                    .style(button::text)
            ]);
        }
        detail = detail.push(column![text(tr("Bot token")).size(13), token_controls].spacing(7));
        let mut allow=column![text(tr("Allowed Telegram user IDs")).size(13),text(tr("Numeric IDs from @userinfobot, one per box. Only these users can message this connection.")).size(12).color(p.muted)].spacing(7);
        for (index, value) in self.allowed.iter().enumerate() {
            allow = allow.push(
                row![
                    crate::wayland::ime_input(text_input(tr("Enter an ID"), value)
                        .on_input(move |value| Message::Allowed(index, value))
                        .on_submit(Message::AddAllowed)
                        .padding(9)
                        .size(13)),
                    button(super::ui::icon("close", 14, p.muted))
                        .on_press_maybe((!self.saving).then_some(Message::RemoveAllowed(index)))
                        .padding(7)
                        .style(button::text)
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        allow = allow.push(row![
            button(
                row![
                    super::ui::icon("add", 12, p.muted),
                    text(tr("Add another")).size(12)
                ]
                .spacing(4)
            )
            .on_press_maybe((!self.saving).then_some(Message::AddAllowed))
            .padding([3, 0])
            .style(button::text),
            Space::new().width(Fill),
            button(text(tr("Open docs")).size(12))
                .on_press(Message::OpenLink("https://t.me/userinfobot".into()))
                .style(button::text)
        ]);
        detail = detail.push(allow).push(column![
            text(tr("CLIProxyAPI operators")).size(13),
            text(tr("Allowed user IDs that can check account health and quota with /cpa.")).size(12).color(p.muted),
            text_input(tr("Comma-separated Telegram user IDs"), &self.cpa_operators)
                .on_input(Message::CpaOperators).padding(9).size(13),
        ].spacing(7));
        if let Some(inbox) = &self.inbox {
            let allowed = self.saved.as_ref().map(|settings| &settings.allowed);
            let mut users = BTreeMap::new();
            for message in &inbox.messages {
                if allowed.is_some_and(|ids| ids.contains(&message.user_id)) {
                    users.insert(message.user_id, message.sender.clone());
                }
            }
            detail = detail.push(section(tr("INBOX"), p.muted));
            if users.is_empty() {
                detail = detail.push(
                    text(tr("Messages from allowed users will appear here."))
                        .size(12)
                        .color(p.muted),
                );
            }
            let mut people = row![].spacing(6);
            for (user, name) in users {
                people = people.push(
                    button(text(format!("{name} · {user}")).size(11))
                        .on_press(Message::SelectUser(user))
                        .padding([5, 8])
                        .style(if self.selected_user == Some(user) {
                            button::secondary
                        } else {
                            button::text
                        }),
                );
            }
            detail = detail.push(people);
            if let Some(user) = self.selected_user {
                let mut conversation = column![].spacing(10);
                for message in inbox
                    .messages
                    .iter()
                    .filter(|message| message.user_id == user)
                    .rev()
                    .take(100)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    conversation = conversation.push(
                        column![
                            text(if message.outgoing {
                                tr("You")
                            } else {
                                &message.sender
                            })
                            .size(11)
                            .color(p.muted),
                            text(&message.text).size(13)
                        ]
                        .spacing(3),
                    );
                }
                detail = detail.push(
                    container(scrollable(conversation).height(240))
                        .padding(12)
                        .width(Fill)
                        .style(move |_| container::Style {
                            border: Border {
                                color: p.border,
                                width: 1.0,
                                radius: 6.0.into(),
                            },
                            ..Default::default()
                        }),
                );
                detail = detail.push(
                    row![
                        crate::wayland::ime_input(text_input(tr("Reply…"), &self.reply)
                            .on_input(Message::Reply)
                            .on_submit(Message::Send)
                            .padding(9)
                            .size(13)),
                        button(
                            text(if self.sending {
                                tr("Sending…")
                            } else {
                                tr("Send reply")
                            })
                            .size(12)
                        )
                        .on_press_maybe(
                            (self.status == Status::Connected
                                && !self.sending
                                && !self.reply.trim().is_empty())
                            .then_some(Message::Send)
                        )
                        .padding([8, 12])
                    ]
                    .spacing(8),
                );
            }
        }
        detail=detail.push(text(tr("Replies are sent only when you choose Send reply. Telegram is the available native adapter in this build.")).size(11).color(p.muted));
        let working = matches!(
            self.status,
            Status::Connecting | Status::Connected | Status::Retrying
        );
        let actions = row![
            text(if self.dirty {
                tr("Unsaved changes")
            } else {
                self.status.label()
            })
            .size(12)
            .color(p.muted),
            Space::new().width(Fill),
            button(
                text(if self.saving {
                    "Saving..."
                } else {
                    tr("Save changes")
                })
                .size(12)
            )
            .on_press_maybe((self.dirty && !self.saving).then_some(Message::Save))
            .padding([7, 12])
            .style(button::secondary),
            button(text(if working { tr("Disable") } else { tr("Enable") }).size(12))
                .on_press_maybe((!self.saving).then_some(if working {
                    Message::Disconnect
                } else {
                    Message::Connect
                }))
                .padding([7, 12])
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        if self.platforms.selected.is_some() {
            return column![header, row![rail, rule::vertical(1), super::platforms::detail(&self.platforms, dark)].height(Fill)].height(Fill).into();
        }
        let main = column![
            scrollable(
                container(detail)
                    .padding(Padding {
                        top: 16.0,
                        right: 24.0,
                        bottom: 24.0,
                        left: 24.0
                    })
                    .max_width(720)
                    .width(Fill)
            )
            .height(Fill),
            rule::horizontal(1),
            container(actions).padding([12, 20])
        ]
        .height(Fill)
        .width(Fill);
        column![header, row![rail, rule::vertical(1), main].height(Fill)]
            .height(Fill)
            .into()
    }
}
fn section(label: &str, color: Color) -> Element<'_, Message> {
    container(text(label).size(11).font(semibold()).color(color))
        .padding(Padding {
            top: 9.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .into()
}
fn semibold() -> Font {
    Font {
        weight: iced::font::Weight::Semibold,
        ..crate::appearance::font()
    }
}
fn telegram_icon(size: u16) -> Element<'static, Message> {
    // Original Messaging platform icon: Simple Icons Telegram (#26A5E4).
    let source = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24' fill='#26A5E4'><path d='M12 0A12 12 0 0 0 0 12a12 12 0 0 0 12 12 12 12 0 0 0 12-12A12 12 0 0 0 12 0zm5.59 7.205c.1-.002.321.023.465.14.12.099.153.232.17.326.016.093.036.306.02.472-.18 1.898-.962 6.502-1.36 8.627-.168.9-.499 1.202-.82 1.23-.696.065-1.225-.46-1.9-.902-1.056-.693-1.653-1.124-2.678-1.8-1.185-.78-.417-1.21.258-1.91.177-.184 3.247-2.977 3.307-3.23.008-.032.014-.15-.056-.212-.07-.062-.174-.041-.25-.024-.106.024-1.793 1.14-5.061 3.345-.48.33-.913.49-1.302.481-.428-.009-1.252-.242-1.865-.44-.751-.245-1.349-.374-1.297-.79.027-.215.323-.435.887-.66 3.499-1.525 5.832-2.53 7-3.015 3.333-1.386 4.026-1.627 4.478-1.635z'/></svg>";
    svg(super::ui::cached_svg(source.to_owned()))
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .into()
}
