//! All local lists for one refresh come from the same validated catalog.
use super::*;
use mercury_library::CatalogSnapshot;

impl Mercury {
    fn read_catalog(&mut self) -> Option<CatalogSnapshot> {
        match self.library.as_ref()?.catalog_snapshot() {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                self.error(crate::tr_format!("Could not list chats: {error:#}", "无法列出聊天：{error:#}", "無法列出聊天：{error:#}"));
                None
            }
        }
    }

    pub(super) fn startup_catalog(&mut self, requested: Option<&str>) -> Option<SessionSummary> {
        let catalog = self.read_catalog()?;
        let had_chats = catalog
            .has_sessions(&SessionQuery {
                hide_empty: true,
                ..Default::default()
            })
            .unwrap_or(false);
        self.onboarding = onboarding::State::load(catalog.root(), had_chats);
        self.project = catalog.selected_project().cloned();
        self.projects = catalog.projects().to_vec();
        if self.connections.config.mode != connections::Mode::Local {
            // A remote route restores its own tabs and reads its own last-session marker.
            return None;
        }
        self.tabs = tabs::State::load(&catalog);
        self.refresh_local_sessions(&catalog);
        // An explicit second window takes precedence over the reopen preference.
        if let Some(chat) = requested.and_then(|id| catalog.session(id)) {
            return Some(chat);
        }
        if !self.appearance.preferences.reopen_last_chat {
            return None;
        }
        self.tabs
            .active
            .as_deref()
            .and_then(|id| catalog.session(id))
            .or_else(|| catalog.active_session())
    }

    pub(super) fn restore_local_sidebar(
        &mut self,
        requested: Option<&SessionSummary>,
    ) -> Option<SessionSummary> {
        let catalog = self.read_catalog()?;
        if let Some(summary) = requested {
            self.projects = catalog.projects().to_vec();
            self.project = self
                .projects
                .iter()
                .find(|p| Some(&p.id) == summary.project_id.as_ref())
                .cloned();
        }
        self.tabs = tabs::State::load(&catalog);
        self.refresh_local_sessions(&catalog);
        catalog.active_session()
    }

    fn needs_archive_hint(&self) -> bool {
        self.connections.config.mode == connections::Mode::Local
            && self.archive_filter == ArchiveFilter::Active
            && self.sessions.iter().all(|s| !self.visible_session(s))
    }

    fn has_archived(&self, catalog: &CatalogSnapshot) -> bool {
        catalog
            .has_sessions(&SessionQuery {
                project_id: self.project.as_ref().map(|p| p.id.clone()),
                archive: ArchiveFilter::Archived,
                hide_empty: true,
                ..Default::default()
            })
            .unwrap_or(false)
    }

    pub(super) fn refresh_archived_availability(&mut self) {
        self.has_archived_sessions = self.needs_archive_hint()
            && self
                .library
                .as_ref()
                .and_then(|lib| lib.catalog_snapshot().ok())
                .is_some_and(|catalog| self.has_archived(&catalog));
    }

    pub(super) fn refresh_sessions(&mut self) {
        if self.connections.config.mode != connections::Mode::Local {
            self.has_archived_sessions = false;
            self.list_gateway_chats();
        } else if let Some(catalog) = self.read_catalog() {
            self.refresh_local_sessions(&catalog);
        } else {
            self.has_archived_sessions = false;
        }
    }

    fn refresh_local_sessions(&mut self, catalog: &CatalogSnapshot) {
        match catalog.list_sessions(&SessionQuery {
            project_id: self.project.as_ref().map(|p| p.id.clone()),
            archive: self.archive_filter,
            pinned: None,
            search: self.search.clone(),
            hide_empty: true,
            include_hidden: false,
        }) {
            Ok(sessions) => self.sessions = sessions,
            Err(error) => self.error(crate::tr_format!("Could not list chats: {error:#}", "无法列出聊天：{error:#}", "無法列出聊天：{error:#}")),
        }
        self.has_archived_sessions = self.needs_archive_hint() && self.has_archived(catalog);
        for summary in &self.sessions {
            self.tabs.summary(summary);
        }
        if let Some(current) = &self.current {
            self.tabs.summary(current);
        }
        if matches!(self.screen, Screen::CommandCenter | Screen::Agents) {
            self.command_sessions_from(catalog);
        }
    }

    pub(super) fn refresh_command_center(&mut self) {
        if self.chat.is_remote() {
            self.command_sessions.clear();
            self.command_error = None;
            return;
        }
        let Some(library) = &self.library else {
            self.command_error = Some(tr("Local library is unavailable").into());
            return;
        };
        match library.catalog_snapshot() {
            Ok(catalog) => self.command_sessions_from(&catalog),
            Err(error) => {
                self.command_error = Some(crate::tr_format!("Could not list local sessions: {error:#}", "无法列出本地会话：{error:#}", "無法列出本機工作階段：{error:#}"))
            }
        }
    }

    fn command_sessions_from(&mut self, catalog: &CatalogSnapshot) {
        match catalog.list_sessions(&SessionQuery {
            archive: ArchiveFilter::All,
            ..Default::default()
        }) {
            Ok(sessions) => {
                self.command_sessions = sessions;
                self.command_error = None;
            }
            Err(error) => {
                self.command_error = Some(crate::tr_format!("Could not list local sessions: {error:#}", "无法列出本地会话：{error:#}", "無法列出本機工作階段：{error:#}"))
            }
        }
    }
}

// Route picker and composer imports through the currently selected local catalog.
impl Mercury {
    pub(super) fn import_blocker(&self) -> Option<&'static str> {
        if !self.local_import_route() {
            Some(tr("Open a local profile first"))
        } else if self.running {
            Some(tr("Finish the active response before importing a session."))
        } else {
            None
        }
    }

    pub(super) fn update_import(&mut self, action: imports::Message) -> Task<Message> {
        // A click can arrive after switching routes. Still accept completions
        // so a copy already in flight can clear its busy state.
        if action.requires_local() && let Some(reason) = self.import_blocker()
        {
            self.note(reason);
            return Task::none();
        }
        let profile_finished = matches!(action, imports::Message::Profile(imports::profile::Action::Applied(_)));
        let finished = matches!(action, imports::Message::Imported(_));
        let project = self.project.as_ref().map(|p| p.id.clone());
        let (task, selected) = self.imports.update(action, self.library.clone(), project);
        if profile_finished && self.local_import_route() {
            if let Some(catalog) = self.read_catalog() {
                self.projects = catalog.projects().to_vec();
                self.refresh_local_sessions(&catalog);
            }
        } else if finished && self.local_import_route() {
            self.refresh_sessions();
        }
        if let Some(selected) = selected {
            self.open_chat(selected);
        }
        task.map(Message::Import)
    }

    pub(super) fn import_from_composer(&mut self, path: &str) -> Task<Message> {
        if let Some(reason) = self.import_blocker() {
            self.note(reason);
            return Task::none();
        }
        if self.imports.busy() || self.slash.history_busy == Some(self.run_id) {
            self.note(tr("Wait for the chat history update to finish."));
            return Task::none();
        }
        if self.draft_files.pending > 0 || !self.draft_files.files.is_empty() {
            self.note(tr("Remove attachments before importing sessions."));
            return Task::none();
        }
        self.composer = text_editor::Content::new();
        let _ = self.save_draft();
        self.slash.reset_picker();
        let open = self.update(Message::Navigate(Screen::Import));
        let copy = self.update_import(imports::Message::Import(imports::Selection::File(
            path.to_owned(),
        )));
        Task::batch([open, copy])
    }
}

#[cfg(test)]
mod tests;
