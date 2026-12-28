//! Browse connected machines without changing the selected chat's owner.
//! A row is addressed by its exact connection and session id, never by the
//! displayed machine/profile name or an index into a page.
use super::*;
use crate::{appearance::text, ui::quiet_button};
use iced::{
    Alignment, Fill,
    widget::{Space, button, column, container, row},
};
use std::{collections::HashSet, sync::Weak, time::Duration};

mod actions;
#[cfg(test)]
mod tests;

const PAGE: usize = 8;
const MAX_REMOTE: usize = 1_000;

#[derive(Default)]
pub(crate) struct List {
    sections: Vec<Section>,
    order: Vec<(usize, usize)>,
    page: usize,
    query: String,
}

struct Section {
    owner: Arc<Owner>,
    rows: Vec<SessionSummary>,
    loading: bool,
    failed: bool,
}

/// Weak handles keep a disconnected account's credentials out of pending UI
/// events. The owning profile root also fences a switch between local profiles.
#[derive(Clone)]
pub(crate) struct Owner {
    root: PathBuf,
    label: String,
    profile: String,
    socket: Option<Weak<remote::Connection>>,
    saved_id: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Loaded {
    profile: String,
    rows: Vec<SessionSummary>,
}

#[derive(Clone)]
pub(crate) enum Event {
    Toggle,
    Refresh,
    Retry(Arc<Owner>),
    Loaded(Arc<Owner>, Result<Arc<Loaded>, ()>),
    Search(String),
    Page(usize),
    Open(Arc<Owner>, String),
    Stop(Arc<Owner>, String, u64),
}

// Apply the same rule when listing a local chat and revalidating it on open.
fn personal_chat(row: &SessionSummary) -> bool {
    row.roster_audience.is_none() && row.bot.is_none()
}

impl Owner {
    fn display_label(&self) -> &str {
        // Saved names are user input, even when identical to a catalog key.
        if self.saved_id.is_some() { &self.label } else { tr(&self.label) }
    }

    fn local(root: &Path) -> Self {
        Self {
            root: root.into(),
            label: "This device".into(),
            profile: mercury_library::profiles::name_for_home(root).to_owned(),
            socket: None,
            saved_id: None,
        }
    }

    fn remote(app: &Mercury, root: &Path, conn: &Arc<remote::Connection>) -> Option<Self> {
        let origin = conn.route.auth_origin()?;
        if !conn.matches(root, &conn.route) {
            return None;
        }
        let saved = app
            .connections
            .config
            .registry
            .gateways
            .iter()
            .find(|entry| {
                matches!(
                    entry.mode,
                    connections::Mode::Remote | connections::Mode::Cloud
                ) && entry.url.trim().trim_end_matches('/') == origin
            });
        if saved.is_none()
            && !app
                .chat
                .connection
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(live, conn))
        {
            return None;
        }
        let label = saved
            .map(|row| row.label.clone())
            .unwrap_or_else(|| "Selected gateway".into());
        Some(Self {
            root: root.into(),
            label,
            profile: conn.route.profile().unwrap_or("default").to_owned(),
            socket: Some(Arc::downgrade(conn)),
            saved_id: saved.map(|row| row.id.clone()),
        })
    }

    fn present(&self, app: &Mercury) -> bool {
        if !app
            .library
            .as_ref()
            .is_some_and(|lib| lib.root() == self.root)
        {
            return false;
        }
        let Some(handle) = &self.socket else {
            return true;
        };
        let Some(conn) = handle.upgrade() else {
            return false;
        };
        app.gateway_pool
            .get(&conn.route)
            .is_some_and(|live| Arc::ptr_eq(live, &conn))
    }

    fn selected(&self, app: &Mercury) -> bool {
        if !self.present(app) {
            return false;
        }
        let Some(active) = &app.chat.connection else {
            return false;
        };
        match &self.socket {
            Some(socket) => socket.ptr_eq(&Arc::downgrade(active)),
            None => matches!(active.route, remote::Route::Local),
        }
    }

    /// Never retry a saved gateway with a previous sign-in after its URL,
    /// credentials or TLS pin have changed, even if the label is unchanged.
    fn connection(&self, app: &Mercury) -> Option<Arc<remote::Connection>> {
        if !self.present(app) {
            return None;
        }
        let conn = self.socket.as_ref()?.upgrade()?;
        let expected = if self.selected(app) {
            remote::Route::selected(&self.root, &app.connections).ok()?
        } else {
            let entry = app
                .connections
                .config
                .registry
                .get(self.saved_id.as_deref()?)?;
            if !matches!(
                entry.mode,
                connections::Mode::Remote | connections::Mode::Cloud
            ) {
                return None;
            }
            remote::Route::remote(&self.root, &entry.url, &entry.tls_ca)
                .ok()?
                .for_stock_profile(&self.profile)
                .ok()?
        };
        conn.matches(&self.root, &expected).then_some(conn)
    }

    fn remote_rows(&self, conn: &remote::Connection, reply: Value) -> Result<Loaded, ()> {
        let key = conn.route.view_key().ok_or(())?;
        let profile = reply["profile_name"].as_str().unwrap_or(&self.profile);
        if profile.trim().is_empty()
            || profile.len() > 64
            || profile.chars().any(char::is_control)
            || (conn.is_stock() && profile != self.profile)
        {
            return Err(());
        }
        let rows = reply["sessions"].as_array().ok_or(())?;
        let (audience, projects) = scope_flags(&reply);
        let mut seen = HashSet::new();
        let rows = rows
            .iter()
            .take(MAX_REMOTE)
            .filter(|row| row["roster_audience"].is_null() && row["bot"].is_null())
            .filter(|row| row["profile"].as_str().is_none_or(|name| name == profile))
            .filter(|row| {
                !audience
                    || remote::in_project_scope(row, None)
                    || (projects
                        && row["project_id"]
                            .as_str()
                            .is_some_and(|id| remote::in_project_scope(row, Some(id))))
            })
            .filter_map(|row| remote::remote_summary(&self.root, &key, row))
            .filter(|row| !row.archived && seen.insert(row.id.clone()))
            .collect();
        Ok(Loaded {
            profile: profile.to_owned(),
            rows,
        })
    }

    fn load(self: &Arc<Self>, app: &Mercury) -> Task<Message> {
        let local = self.socket.is_none().then(|| app.library.clone()).flatten();
        let connection = self.connection(app);
        let owner = self.clone();
        let reply = self.clone();
        Task::perform(
            async move {
                if let Some(library) = local {
                    return tokio::task::spawn_blocking(move || {
                        library
                            .list_sessions(&SessionQuery {
                                hide_empty: true,
                                ..Default::default()
                            })
                            .map(|rows| Loaded {
                                profile: owner.profile.clone(),
                                rows: rows.into_iter().filter(personal_chat).collect(),
                            })
                            .map_err(|_| ())
                    })
                    .await
                    .map_err(|_| ())?;
                }
                let conn = connection.ok_or(())?;
                let result = tokio::time::timeout(
                    Duration::from_secs(12),
                    conn.request(
                        "session.list",
                        json!({"scope":"stored","archive":"active","limit":MAX_REMOTE}),
                    ),
                )
                .await
                .map_err(|_| ())?
                .map_err(|_| ())?;
                owner.remote_rows(&conn, result)
            },
            move |result| Message::MachineChats(Event::Loaded(reply.clone(), result.map(Arc::new))),
        )
    }
}

impl List {
    /// Hide previously visible titles on access changes. Replace the handle to
    /// discard any in-flight response that used the previous permissions.
    pub(crate) fn invalidate(&mut self, route: &remote::Route) {
        for section in &mut self.sections {
            let connection = section.owner.socket.as_ref().and_then(Weak::upgrade);
            if connection.is_some_and(|c| &c.route == route) {
                section.owner = Arc::new((*section.owner).clone());
                section.rows.clear();
                section.failed = true;
                section.loading = false;
            }
        }
        self.index();
    }

    fn contains(&self, owner: &Arc<Owner>) -> bool {
        self.sections.iter().any(|s| Arc::ptr_eq(&s.owner, owner))
    }
    // Build the order once per response. Drawing and paging should not
    // reparse or sort thousands of timestamps.
    fn index(&mut self) {
        let sections = &self.sections;
        self.order = sections
            .iter()
            .enumerate()
            .flat_map(|(index, section)| (0..section.rows.len()).map(move |row| (index, row)))
            .collect();
        self.order.sort_by_cached_key(|&(index, row)| {
            let owner = &sections[index].owner;
            let row = &sections[index].rows[row];
            let stamp = row.last_active.as_ref().unwrap_or(&row.updated_at);
            let time = chrono::DateTime::parse_from_rfc3339(stamp)
                .ok()
                .map(|date| date.timestamp_millis());
            (
                std::cmp::Reverse(time),
                &owner.label,
                &owner.profile,
                &row.id,
            )
        });
    }

    fn filtered_rows<'a>(&'a self, app: &Mercury) -> Vec<(&'a Arc<Owner>, &'a SessionSummary)> {
        let query = self.query.trim().to_lowercase();
        let present: Vec<_> = self
            .sections
            .iter()
            .map(|section| section.owner.present(app))
            .collect();
        self.order
            .iter()
            .filter(|(index, _)| present[*index])
            .map(|&(index, row)| {
                let section = &self.sections[index];
                (&section.owner, &section.rows[row])
            })
            .filter(|(owner, row)| {
                query.is_empty()
                    || [row.title.as_str(), &owner.label, owner.display_label(), &owner.profile]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&query))
            })
            .collect()
    }
}

/// Composer strip copy while this chat's machine cannot answer. A saved machine name is shown
/// when the route has one; otherwise the copy stays generic.
fn machine_unreachable(machine: Option<&str>) -> String {
    match machine {
        Some(machine) => crate::tr_format!("{machine} is unreachable", "{machine} 无法连接", "{machine} 無法連線"),
        None => crate::tr_format!("Machine unreachable", "机器无法连接", "機器無法連線"),
    }
}

impl Mercury {
    pub(crate) fn gateway_offline(&mut self, source: std::sync::Weak<remote::Connection>) -> Task<Message> {
        let Some(conn) = source.upgrade() else { return Task::none() };
        let route = &conn.route;
        if !self.gateway_pool.get(route).is_some_and(|live| Arc::ptr_eq(live, &conn)) {
            return Task::none();
        }
        // Retire outstanding rows, but keep the pooled connection for Retry.
        self.machines.invalidate(route);
        if self.chat.connection().as_ref().is_some_and(|active| Arc::ptr_eq(active, &conn)) {
            self.bots.clear_remote(); teams::disconnected(self,route);
            return self.gateway_update(remote::Update::Offline(tr("Gateway disconnected").into()));
        }
        Task::none()
    }

    /// This chat's own machine is offline/unreachable: its painted transcript and draft stay, but
    /// Send and its controls are held until the same machine answers again.
    pub(crate) fn connection_lost(&self) -> bool {
        let Some(connection) = &self.chat.connection else { return false };
        self.chat.offline || matches!(connection.state(), mercury_gateway::client::ConnectionState::Closed | mercury_gateway::client::ConnectionState::Error)
    }
    /// Saved name of this chat's machine, when its route names a saved gateway.
    fn chat_machine_name(&self) -> Option<String> {
        let origin = self.chat.connection.as_ref()?.route.auth_origin()?;
        self.connections.config.registry.gateways.iter()
            .find(|entry| matches!(entry.mode, connections::Mode::Remote | connections::Mode::Cloud)
                && entry.url.trim().trim_end_matches('/') == origin)
            .map(|entry| entry.label.trim().to_owned())
            .filter(|label| !label.is_empty())
    }
    /// Compact strip copy while this chat's machine is unreachable; `None` when it can send.
    pub(crate) fn connection_notice(&self) -> Option<String> {
        self.connection_lost().then(|| machine_unreachable(self.chat_machine_name().as_deref()))
    }
    /// Re-arm the open chat's resume after its machine dropped: one click redials and resumes the
    /// same session. The notice stays until the machine actually answers and sends a snapshot.
    pub(crate) fn retry_chat_connection(&mut self) -> Task<Message> {
        if !self.connection_lost() { return Task::none(); }
        self.refresh_gateway_chat()
    }

    pub(crate) fn show_machine_chats(&self) -> bool {
        !self.machines.sections.is_empty()
    }
    pub(crate) fn has_other_machines(&self) -> bool {
        self.show_machine_chats()
            || self
                .gateway_pool
                .keys()
                .any(|route| route.auth_origin().is_some())
    }
    pub(crate) fn machine_toggle(&self) -> Element<'_, Message> {
        let label = if self.show_machine_chats() {
            tr("Back to this machine")
        } else {
            tr("All connected machines")
        };
        button(text(label).size(12))
            .style(quiet_button)
            .padding([5, 8])
            .width(Fill)
            .on_press(Message::MachineChats(Event::Toggle))
            .into()
    }
    pub(crate) fn machine_chats(&self) -> Element<'_, Message> {
        use iced::widget::text_input;
        let list = &self.machines;
        let rows = list.filtered_rows(self);
        let pages = rows.len().div_ceil(PAGE).max(1);
        let page = list.page.min(pages - 1);
        let mut body = column![
            row![
                text(tr("Connected chats")).size(14),
                Space::new().width(Fill),
                button(text(tr("Refresh")).size(12))
                    .style(quiet_button)
                    .on_press(Message::MachineChats(Event::Refresh))
            ]
            .align_y(Alignment::Center),
            text_input(tr("Search chats or machines"), &list.query)
                .size(12)
                .on_input(|q| Message::MachineChats(Event::Search(q))),
        ]
        .spacing(5);
        for section in &list.sections {
            let owner = &section.owner;
            if section.failed || !owner.present(self) {
                body = body.push(
                    row![
                        text(crate::tr_format!("{} · {} unavailable", "{} · {} 不可用", "{} · {} 無法使用",
                            owner.display_label(), owner.profile))
                            .size(11)
                            .width(Fill),
                        button(text(tr("Retry")).size(11))
                            .style(quiet_button)
                            .on_press(Message::MachineChats(Event::Retry(owner.clone())))
                    ]
                    .align_y(Alignment::Center),
                );
            } else if section.loading {
                body = body.push(text(crate::tr_format!("Loading {}…", "正在加载 {}…", "正在載入 {}…", owner.display_label())).size(11));
            }
        }
        if rows.is_empty() && !list.sections.iter().any(|s| s.loading) {
            body = body.push(text(tr("No matching chats")).size(12));
        }
        for &(owner, chat) in rows.iter().skip(page * PAGE).take(PAGE) {
            let label = column![
                text(chat.title.chars().take(50).collect::<String>()).size(13),
                text(format!("{} · {}", owner.display_label(), owner.profile)).size(11),
            ]
            .spacing(2);
            let mut line = row![
                button(label)
                    .padding([5, 6])
                    .width(Fill)
                    .style(quiet_button)
                    .on_press(Message::MachineChats(Event::Open(
                        owner.clone(),
                        chat.id.clone()
                    )))
            ]
            .align_y(Alignment::Center);
            if owner.selected(self)
                && self.running
                && self.chat.ready
                && self
                    .current
                    .as_ref()
                    .is_some_and(|row| row.directory == chat.directory && row.id == chat.id)
            {
                line = line.push(
                    button(text(tr("Stop")).size(11))
                        .style(quiet_button)
                        .on_press_maybe((!self.stopping).then(|| {
                            Message::MachineChats(Event::Stop(
                                owner.clone(),
                                chat.id.clone(),
                                self.chat.generation,
                            ))
                        })),
                );
            }
            body = body.push(line);
        }
        if pages > 1 {
            let go = |next| Message::MachineChats(Event::Page(next));
            body = body.push(
                row![
                    button(text(tr("Previous")).size(11))
                        .style(quiet_button)
                        .on_press_maybe(page.checked_sub(1).map(go)),
                    text(format!("{} / {pages}", page + 1)).size(11),
                    button(text(tr("Next")).size(11))
                        .style(quiet_button)
                        .on_press_maybe((page + 1 < pages).then(|| go(page + 1))),
                ]
                .spacing(7)
                .align_y(Alignment::Center),
            );
        }
        container(body).padding([5, 8]).width(Fill).into()
    }
}
