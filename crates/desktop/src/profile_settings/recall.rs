//! The cache belongs to one opt-in and one open private socket. It never
//! infers an owner from a display name or rebuilds its contents from a chat.
use crate::remote::{Connection, Route};
use iced::Task;
use mercury_gateway::client::ConnectionState;
use mercury_local_prompt_history_plugin as history;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum Action {
    Toggle(PathBuf, bool),
    Saved(PathBuf, Uuid, bool),
    Loaded(Uuid, Option<Vec<String>>),
    Retry(Uuid),
    Accept(Ticket),
    Dismiss(Ticket),
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PromptRecall([redacted])")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Ticket {
    revision: Uuid,
    chat: String,
    edit: u64,
    index: usize,
}

struct Binding {
    connection: Weak<Connection>,
    socket: watch::Receiver<ConnectionState>,
}

impl Binding {
    fn current(&self, conn: &Arc<Connection>) -> bool {
        self.connection.ptr_eq(&Arc::downgrade(conn))
            && conn.is_open()
            && self.socket.has_changed().is_ok_and(|changed| !changed)
    }
}

#[derive(Default)]
pub(crate) struct State {
    consent: Option<Uuid>,
    saving: Option<Uuid>,
    binding: Option<Binding>,
    entries: Vec<String>,
    revision: Uuid,
    dismissed: Option<Ticket>,
    pending: Option<String>,
    unavailable: bool,
    loaded: bool,
}

impl State {
    pub(crate) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn toggle(&mut self, root: PathBuf, on: bool) -> Task<Action> {
        if self.saving.is_some() {
            return Task::none();
        }
        let request = Uuid::new_v4();
        *self = Self {
            saving: Some(request),
            ..Self::default()
        };
        let target = root.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || history::set_enabled(&target, on))
                    .await
                    .is_ok_and(|result| result.is_ok())
            },
            move |ok| Action::Saved(root.clone(), request, ok),
        )
    }

    pub(crate) fn saved(&mut self, root: &Path, id: Uuid) -> bool {
        if self.saving != Some(id) {
            return false;
        }
        self.saving = None;
        self.load(root);
        true
    }

    pub(crate) fn enabled(&self) -> bool {
        self.consent.is_some()
    }

    pub(crate) fn load(&mut self, root: &Path) {
        let consent = history::consent(root);
        if self.consent != consent {
            *self = Self {
                consent,
                ..Self::default()
            };
        }
    }

    fn clear(&mut self) {
        if self.binding.is_some() {
            *self = Self {
                consent: self.consent,
                ..Self::default()
            };
        }
    }

    pub(crate) fn sync(
        &mut self,
        root: Option<&Path>,
        conn: Option<Arc<Connection>>,
        refresh: bool,
    ) -> Task<Action> {
        let Some(root) = root else {
            self.clear();
            return Task::none();
        };
        if self.saving.is_some() {
            return Task::none();
        }
        if refresh {
            self.load(root);
        }
        let Some(consent) = self.consent else {
            return Task::none();
        };
        let Some(conn) = conn.filter(|c| c.matches(root, &Route::Local) && c.is_open()) else {
            self.clear();
            return Task::none();
        };
        if self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.current(&conn))
        {
            return Task::none();
        }
        self.clear();
        self.binding = Some(Binding {
            connection: Arc::downgrade(&conn),
            socket: conn.recall_socket(),
        });
        self.request(conn, consent, None)
    }

    fn request(
        &mut self,
        conn: Arc<Connection>,
        consent: Uuid,
        sent: Option<String>,
    ) -> Task<Action> {
        // Invalidate earlier reads at submission acknowledgement, before
        // waiting for the write. Never insert an unconfirmed prompt locally.
        self.revision = Uuid::new_v4();
        self.loaded = false;
        self.dismissed = None;
        let revision = self.revision;
        let socket = conn.recall_socket();
        Task::perform(retrieve(conn, socket, consent, sent), move |result| {
            Action::Loaded(revision, result)
        })
    }

    fn current(&self, root: &Path, conn: &Arc<Connection>) -> bool {
        self.enabled()
            && conn.matches(root, &Route::Local)
            && self
                .binding
                .as_ref()
                .is_some_and(|binding| binding.current(conn))
            && self.consent == history::consent(root)
    }

    pub(crate) fn receive(
        &mut self,
        root: &Path,
        conn: &Arc<Connection>,
        revision: Uuid,
        entries: Option<Vec<String>>,
    ) {
        if revision != self.revision || !self.current(root, conn) {
            return;
        }
        self.loaded = true;
        self.unavailable = entries.is_none();
        if self.unavailable {
            self.pending = None;
        }
        self.entries = entries.unwrap_or_default();
    }

    pub(crate) fn retry_action(&self) -> Option<Action> {
        (self.loaded && self.unavailable).then_some(Action::Retry(self.revision))
    }

    pub(crate) fn retry(
        &mut self,
        root: &Path,
        conn: Arc<Connection>,
        revision: Uuid,
    ) -> Task<Action> {
        if revision != self.revision || self.retry_action().is_none() || !self.current(root, &conn)
        {
            return Task::none();
        }
        // Read only. A failed acknowledgement must never resubmit the prompt.
        self.request(conn, self.consent.unwrap(), None)
    }

    pub(crate) fn begin(&mut self, id: &str, composer: bool) {
        self.pending =
            (composer && self.binding.is_some() && !self.unavailable).then(|| id.to_owned());
    }

    pub(crate) fn sent(
        &mut self,
        root: &Path,
        conn: Arc<Connection>,
        id: &str,
        text: Option<&str>,
    ) -> Task<Action> {
        if self.pending.take().as_deref() != Some(id)
            || !self.current(root, &conn)
            || self.unavailable
        {
            return Task::none();
        }
        let Some(prompt) = text.filter(|s| history::eligible(s)) else {
            self.entries.clear();
            self.revision = Uuid::new_v4();
            return Task::none();
        };
        self.request(conn, self.consent.unwrap(), Some(prompt.to_owned()))
    }

    pub(crate) fn suggestion(
        &self,
        root: &Path,
        conn: &Arc<Connection>,
        chat: &str,
        edit: u64,
        prefix: &str,
    ) -> Option<(Ticket, &str)> {
        if !self.loaded
            || self.entries.is_empty()
            || prefix.trim().is_empty()
            || prefix.starts_with('/')
        {
            return None;
        }
        let (index, text) = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, text)| text.starts_with(prefix) && text.len() > prefix.len())?;
        let ticket = Ticket {
            revision: self.revision,
            chat: chat.to_owned(),
            edit,
            index,
        };
        if self.dismissed.as_ref() == Some(&ticket) || !self.current(root, conn) {
            return None;
        }
        Some((ticket, text))
    }

    pub(crate) fn dismiss(&mut self, ticket: Ticket) {
        self.dismissed = Some(ticket);
    }
}

async fn retrieve(
    conn: Arc<Connection>,
    socket: watch::Receiver<ConnectionState>,
    consent: Uuid,
    sent: Option<String>,
) -> Option<Vec<String>> {
    let current = || socket.has_changed().is_ok_and(|changed| !changed) && conn.is_open();
    if !current() {
        return None;
    }
    let discovery = conn.recall_request("rpc.discover", json!({})).await?;
    if !supported(&discovery) {
        return None;
    }
    if let Some(text) = sent {
        if !current() {
            return None;
        }
        let result = conn
            .recall_request(
                "prompt.history.add",
                json!({"text": text,"generation": consent.to_string()}),
            )
            .await?;
        if result["ok"] != true {
            return None;
        }
    }
    if !current() {
        return None;
    }
    let result = conn
        .recall_request(
            "prompt.history.list",
            json!({"generation": consent.to_string()}),
        )
        .await?;
    let entries = result["entries"].as_array()?;
    Some(
        entries
            .iter()
            .take(history::MAX_ENTRIES)
            .filter_map(|value| value.as_str())
            .filter(|text| history::eligible(text))
            .map(str::to_owned)
            .collect(),
    )
}

fn supported(discovery: &serde_json::Value) -> bool {
    discovery["methods"].as_array().is_some_and(|methods| {
        ["prompt.history.list", "prompt.history.add"]
            .iter()
            .all(|name| methods.iter().any(|value| value.as_str() == Some(*name)))
    })
}

#[cfg(test)]
#[path = "recall_tests.rs"]
mod tests;
