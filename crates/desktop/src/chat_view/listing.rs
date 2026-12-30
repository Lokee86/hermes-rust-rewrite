//! A search or archive filter can change many times during one active chat.
use super::*;
use std::{sync::Weak, time::Duration};

const SEARCH_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone)]
pub(crate) struct Request {
    owner: Weak<remote::Connection>,
    epoch: u64,
    revision: u64,
}

#[derive(Clone)]
pub(crate) enum Event {
    SearchReady(Request),
    Reply(Request, remote::Update),
    Workspace(recovery::Event),
}

pub(crate) fn workspace(event: recovery::Event) -> Message {
    Message::GatewayListing(Event::Workspace(event))
}

impl Request {
    fn current(&self, app: &Mercury) -> bool {
        self.epoch == app.run_id
            && self.revision == app.chat.listing_revision
            && app
                .chat
                .connection
                .as_ref()
                .is_some_and(|active| self.owner.ptr_eq(&Arc::downgrade(active)))
    }
}

impl Mercury {
    pub(super) fn follow_redirected_session(&mut self, source_sid: &str, target: &str) -> Task<Message> {
        let Some(summary) = self.find_chat(target) else {
            self.note(redirect::redirect_notice(""));
            return Task::none();
        };
        // A new draft can arrive while the original submission is in flight.
        let recycle = redirect::should_recycle_draft(self.fresh_draft, self.current.as_ref())
            && self.composer.text().is_empty()
            && self.draft_files.files.is_empty();
        let title = summary.title.clone();
        self.open_gateway_chat(summary);
        // Scope and pending attachment checks can refuse the switch. Preserve their notice.
        if self.current.as_ref().is_some_and(|current| current.id == target) {
            if recycle {
                self.tabs.close(source_sid);
            }
            self.fresh_draft = false;
            self.tabs.committed(target);
            self.save_tabs();
            self.note(redirect::redirect_notice(&title));
        }
        Task::none()
    }

    pub(crate) fn toggle_chat_search(&mut self) -> Task<Message> {
        self.chat_search = !self.chat_search;
        if self.chat_search {
            return widget::operation::focus("mercury-session-search");
        }
        self.search_chats(String::new());
        Task::none()
    }

    pub(crate) fn search_chats(&mut self, value: String) {
        if value == self.search {
            return;
        }
        self.search = value;
        if self.connections.config.mode == connections::Mode::Local || self.search.is_empty() {
            self.refresh_sessions();
            return;
        }
        // Invalidate old replies as soon as the text changes, including during the delay.
        self.has_archived_sessions = false;
        if let Some(request) = self.next_listing() {
            self.chat.tasks.push(Task::perform(
                async { tokio::time::sleep(SEARCH_DELAY).await },
                move |()| Message::GatewayListing(Event::SearchReady(request.clone())),
            ));
        }
    }

    fn next_listing(&mut self) -> Option<Request> {
        self.chat.listing_revision = self.chat.listing_revision.wrapping_add(1);
        Some(Request {
            epoch: self.run_id,
            revision: self.chat.listing_revision,
            owner: Arc::downgrade(self.chat.connection.as_ref()?),
        })
    }

    pub(crate) fn update_listing(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Workspace(event) => return self.recover_workspace(event).map(workspace),
            Event::SearchReady(request) if request.current(self) => self.list_gateway_chats(),
            Event::Reply(request, update) if request.current(self) => {
                return self.gateway_update(update);
            }
            _ => {}
        }
        Task::none()
    }

    pub(crate) fn list_gateway_chats(&mut self) {
        let Some(request) = self.next_listing() else {
            return;
        };
        let Some(conn) = self.chat.connection.clone() else {
            return;
        };
        let archive = match self.archive_filter {
            ArchiveFilter::Active => "active",
            ArchiveFilter::Archived => "archived",
            ArchiveFilter::All => "all",
        };
        let query = json!({"scope":"stored","query":self.search,"archive":archive,"limit":1000});
        let mut tasks = Vec::with_capacity(2);
        if conn.is_stock() {
            if self.connections.stock_profiles.is_empty() {
                let profiles = conn.clone();
                tasks.push(Task::perform(
                    async move { profiles.stock_profiles().await },
                    remote::Update::StockProfiles,
                ));
            }
        } else if matches!(&conn.route, remote::Route::Remote { .. }) {
            let projects = conn.clone();
            tasks.push(Task::perform(
                async move { projects.request("projects.list", json!({})).await },
                remote::Update::Projects,
            ));
        }
        tasks.push(Task::perform(
            async move { conn.request("session.list", query).await },
            remote::Update::Listed,
        ));
        self.chat.tasks.push(
            Task::batch(tasks)
                .map(move |update| Message::GatewayListing(Event::Reply(request.clone(), update))),
        );
    }
}

pub(super) mod workspace_label;

/// Keep project selection and repair on the connection whose folder list was shown.
pub(crate) mod recovery {
    use super::super::*;
    use std::sync::Weak;

    #[derive(Clone)]
    pub(crate) struct Request {
        pub(super) owner: ProjectOwner,
        pub(super) socket: Weak<remote::Connection>,
        pub(super) epoch: u64,
        pub(super) sid: String,
    }

    impl Request {
        pub(super) fn check(self, conn: std::sync::Arc<remote::Connection>) -> iced::Task<Event> {
            iced::Task::future(async move {
                let result = self.inspect(&conn).await;
                Event::Listed(self, result)
            })
        }

        pub(super) fn submit(
            self,
            conn: std::sync::Arc<remote::Connection>,
            params: Value,
        ) -> iced::Task<Event> {
            iced::Task::future(async move {
                let moved = conn.request("session.workspace.move", params).await;
                let refreshed = self.inspect(&conn).await;
                Event::Finished(self, moved, refreshed)
            })
        }

        async fn inspect(&self, conn: &remote::Connection) -> Result<Value, String> {
            conn.request("projects.list", json!({"workspace_session_id":self.sid}))
                .await
        }
    }

    pub(crate) struct Repair {
        pub(super) request: Request,
        revision: i64,
        pub missing: String,
        pub choices: Vec<(String, String)>,
        pub path: String,
        pub busy: bool,
        pub(super) picker: project_folder::Picker<ProjectOwner>,
    }

    impl Repair {
        pub(super) fn from_listing(request: Request, listing: &Value) -> Option<Self> {
            let workspace = &listing["workspace"];
            if workspace["session_id"] != request.sid || workspace["missing"] != true {
                return None;
            }
            let missing = workspace["cwd"].as_str()?.to_owned();
            let choices = listing["projects"]
                .as_array()?
                .iter()
                .filter(|p| p["archived"] != true && p["primary_path"] != missing)
                .filter_map(|p| {
                    Some((
                        p["name"].as_str()?.to_owned(),
                        p["primary_path"].as_str()?.to_owned(),
                    ))
                })
                .collect();
            Some(Self {
                request,
                revision: listing["catalog_revision"].as_i64()?,
                missing,
                choices,
                path: String::new(),
                busy: false,
                picker: Default::default(),
            })
        }

        pub fn epoch(&self) -> u64 {
            self.request.epoch
        }

        pub(super) fn params(&self) -> Value {
            json!({"session_id":self.request.sid, "cwd":self.path.trim(), "expected_catalog_revision":self.revision})
        }
    }

    #[derive(Clone)]
    pub(crate) enum Event {
        Listed(Request, Result<Value, String>),
        Path(u64, String),
        Browse(u64),
        Chosen(u64, u64, Result<Option<PathBuf>, String>),
        Move(u64),
        Finished(Request, Result<Value, String>, Result<Value, String>),
    }

    impl Request {
        fn connection(&self, app: &Mercury) -> Option<Arc<remote::Connection>> {
            let socket = self.socket.upgrade()?;
            (self.epoch == app.run_id
                && app.chat.sid.as_ref() == Some(&self.sid)
                && app.project_owner() == self.owner
                && Arc::ptr_eq(&socket, app.chat.connection.as_ref()?)
                && !socket.is_stock())
            .then_some(socket)
        }
    }

    impl Mercury {
        pub(in crate::chat_view) fn inspect_workspace(&self) -> Task<Event> {
            let (Some(conn), Some(sid)) = (self.chat.connection(), self.chat.sid.clone()) else {
                return Task::none();
            };
            if conn.is_stock() || self.chat.roster_audience.is_some() {
                return Task::none();
            }
            let request = Request {
                owner: self.project_owner(),
                socket: Arc::downgrade(&conn),
                epoch: self.run_id,
                sid,
            };
            request.check(conn)
        }

        fn remember_workspace(&mut self, request: &Request, rows: &Value) {
            self.chat.workspace_label = super::workspace_label::label(rows, &request.sid)
                .map(|label| (request.clone(), label));
        }

        pub(crate) fn statusbar_workspace(&self) -> Option<(String, String)> {
            if let Some((request, label)) = &self.chat.workspace_label
                && request.connection(self).is_some()
            {
                let member = if self.chat.is_remote() {
                    label.reported_project.as_deref()
                } else {
                    self.projects.iter().find(|p| Some(p.id.as_str()) == label.project_id.as_deref())
                        .map(|p| p.name.as_str()).or(label.reported_project.as_deref())
                };
                return Some(label.display(member));
            }
            self.chat_project().map(|p| (p.name.clone(), tr("Change workspace").to_owned()))
        }

        pub(crate) fn workspace_repair(&self) -> Option<&Repair> {
            self.chat
                .recovery
                .as_ref()
                .filter(|state| state.request.connection(self).is_some())
        }

        pub(super) fn recover_workspace(&mut self, event: Event) -> Task<Event> {
            match event {
                Event::Listed(request, Ok(rows)) if request.connection(self).is_some() => {
                    self.remember_workspace(&request, &rows);
                    self.chat.recovery = Repair::from_listing(request, &rows);
                }
                Event::Finished(request, moved, refreshed) => {
                    self.finish_workspace_move(request, moved, refreshed);
                }
                Event::Path(epoch, path) if self.can_repair(epoch) => {
                    if let Some(state) = &mut self.chat.recovery {
                        state.path = path;
                    }
                }
                Event::Browse(epoch) if self.can_repair(epoch) && self.local_projects() => {
                    let owner = self.project_owner();
                    let Some(id) = self
                        .chat
                        .recovery
                        .as_mut()
                        .and_then(|s| s.picker.open(owner, false))
                    else {
                        return Task::none();
                    };
                    return Task::perform(
                        async {
                            tokio::task::spawn_blocking(|| choose_folder(picker::choose))
                                .await
                                .map_err(|e| e.to_string())
                                .and_then(|r| r)
                        },
                        move |result| Event::Chosen(epoch, id, result),
                    );
                }
                Event::Chosen(epoch, id, result) if self.can_repair(epoch) => {
                    let owner = self.project_owner();
                    let Some(state) = &mut self.chat.recovery else {
                        return Task::none();
                    };
                    if state.picker.settle(id, &owner).is_none() {
                        return Task::none();
                    }
                    match result {
                        Ok(Some(path)) => state.path = path.to_string_lossy().into_owned(),
                        Err(error) => self.error(error),
                        Ok(None) => {}
                    }
                }
                Event::Move(epoch) if self.can_repair(epoch) => return self.move_workspace(),
                _ => {}
            }
            Task::none()
        }

        pub(crate) fn can_repair(&self, epoch: u64) -> bool {
            !self.running
                && !self.chat.submitting
                && self.draft_files.pending == 0
                && self
                    .workspace_repair()
                    .is_some_and(|state| !state.busy && state.epoch() == epoch)
        }

        fn move_workspace(&mut self) -> Task<Event> {
            let Some(state) = self.workspace_repair() else {
                return Task::none();
            };
            if state.path.trim().is_empty() || state.picker.is_open() {
                return Task::none();
            }
            let Some(conn) = state.request.connection(self) else {
                return Task::none();
            };
            let params = state.params();
            // A scope-changing session.info can arrive before the RPC response.
            // Resume only after re-reading the project on this same connection.
            if let Some(detach) = self.chat.detach.take() {
                detach.cancel();
            }
            self.run_id = self.run_id.wrapping_add(1);
            self.advance_draft_epoch();
            self.chat.mark_unready();
            let Some(state) = &mut self.chat.recovery else {
                return Task::none();
            };
            state.busy = true;
            state.request.epoch = self.run_id;
            let request = state.request.clone();
            request.submit(conn, params)
        }

        fn finish_workspace_move(
            &mut self,
            request: Request,
            moved: Result<Value, String>,
            refreshed: Result<Value, String>,
        ) {
            let Some(conn) = request.connection(self) else {
                return;
            };
            self.chat.recovery = None;
            if let Ok(rows) = &refreshed {
                let workspace = &rows["workspace"];
                if workspace["session_id"] == request.sid {
                    self.remember_workspace(&request, rows);
                    self.chat.recovery = Repair::from_listing(request.clone(), rows);
                    self.refresh_workspace_owner(workspace);
                }
            }
            match (moved, refreshed) {
                (Err(error), _) | (_, Err(error)) => self.error(error),
                _ => self.banner = None,
            }
            let detach = CancellationToken::new();
            self.chat.detach = Some(detach.clone());
            self.chat.tasks.push(conn.watch(
                request.sid,
                self.run_id,
                detach,
                self.stream_mode.subscribe(),
            ));
            self.refresh_sessions();
            self.sync_terminal_context();
        }

        fn refresh_workspace_owner(&mut self, workspace: &Value) {
            let Some(current) = &mut self.current else {
                return;
            };
            if self.chat.is_remote() {
                current.project_id = workspace["project_id"].as_str().map(str::to_owned);
                if self.chat.scopes_available {
                    self.chat.scope = current.project_id.clone();
                }
            } else if let Some(library) = &self.library {
                if let Err(error) = library.select_session(&current.id) {
                    self.error(error.to_string());
                    return;
                }
                if let Ok(catalog) = library.catalog_snapshot() {
                    self.projects = catalog.projects().to_vec();
                    self.project = catalog.selected_project().cloned();
                    if let Some(row) = catalog.session(&current.id) {
                        *current = row;
                    }
                }
            }
            self.tabs.summary(current);
            let root = self.workspace();
            let files_open = self.right_pane == Some(RightPane::Files);
            let files = self.files.reset(root.filter(|_| files_open));
            if files_open {
                self.chat.tasks.push(files.map(Message::Files));
            }
            let _ = self.git.reset(None);
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod recovery_tests;
