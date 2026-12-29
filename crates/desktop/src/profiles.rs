//! Profiles page (app/profiles): "Each one is its own Mercury — own keys, own
//! memory, own sessions." List, create, rename, delete, edit SOUL.md,
//! export/import, and open a profile in its own window.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use mercury_library::profiles::Profile;
use iced::{Alignment, Color, Element, Fill, Task, widget::{Space, button, column, container, row, scrollable, text_editor, text_input}};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) const INSTRUCTION_SAVE_NOTICE: &str = "SOUL.md saved. New chats use these instructions. Existing chats keep their instructions until you refresh their context.";
pub(super) const INSTRUCTION_SAVE_HINT: &str = "Saving keeps existing chat instructions. Save and refresh an idle chat to apply these changes there.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContextRefresh {
    root: PathBuf,
    profile: PathBuf,
    session: String,
    epoch: u64,
}

#[derive(Debug, Clone)]
pub(super) enum Action {
    Refresh, Select(String), New, NewName(String), Create, Cancel, Rename, RenameValue(String), RenameSave, Delete, ConfirmDelete,
    Soul(text_editor::Action), SaveSoul, SaveSoulAndRefresh, ContextRefreshed(ContextRefresh, Result<Value, String>), Export, Import, Open(String), Search(String),
    /// The agent page's Settings tab at a section; `None` is its Overview ("Back to agents").
    Settings(Option<Section>),
    /// A section whose page lives elsewhere in the app (Capabilities, Messaging, Routines).
    Elsewhere(Section),
    /// Another agent's Model, Voice or Providers, edited in place.
    Prefs(super::agent_prefs::Action),
}

/// The agent's settings sections (agent-settings/settings-routes.ts AGENT_SETTINGS_GROUPS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    General, Instructions, Model, Chat, Memory, Voice, Tools, Skills, Connectors, Plugins, Messaging, Schedules,
    Safety, Browser, Providers, Workspace, Limits,
}

pub(super) const GROUPS: [(&str, &[Section]); 5] = [
    ("Agent", &[Section::General, Section::Instructions]),
    ("Behavior", &[Section::Model, Section::Chat, Section::Memory, Section::Voice]),
    ("Capabilities", &[Section::Tools, Section::Skills, Section::Connectors, Section::Plugins, Section::Messaging, Section::Schedules]),
    ("Access", &[Section::Safety, Section::Browser, Section::Providers]),
    ("Runtime", &[Section::Workspace, Section::Limits]),
];

impl Section {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::General => tr("General"), Self::Instructions => tr("Instructions"), Self::Model => tr("Model"), Self::Chat => tr("Chat"),
            Self::Memory => tr("Memory"), Self::Voice => tr("Voice"), Self::Tools => tr("Tools"), Self::Skills => tr("Skills"),
            Self::Connectors => tr("Connectors & MCP"), Self::Plugins => tr("Plugins"), Self::Messaging => tr("Messaging"),
            Self::Schedules => tr("Routines"), Self::Safety => tr("Safety"), Self::Browser => tr("Browser"), Self::Providers => tr("Providers"),
            Self::Workspace => tr("Workspace"), Self::Limits => tr("Limits"),
        }
    }
    /// The line under the section's title (settings-layout-copy.ts summaries).
    fn summary(self) -> &'static str {
        match self {
            Self::General => tr("Name, folder and whether this is the default agent"),
            Self::Instructions => tr("The persona this agent always uses (SOUL.md)"),
            Self::Model => tr("Context window, subagents and multi-model setups"),
            Self::Chat => tr("Attachments and timezone"),
            Self::Memory => tr("Memory provider and note limits"),
            Self::Voice => tr("Speech in and out"),
            Self::Tools => tr("Toolsets this agent can call"),
            Self::Skills => tr("Skills installed for this agent"),
            Self::Connectors => tr("Connected apps and MCP servers"),
            Self::Plugins => tr("Plugins this agent loads"),
            Self::Messaging => tr("The platforms this agent answers on"),
            Self::Schedules => tr("Routines this agent runs on a schedule"),
            Self::Safety => tr("Timeouts, allowlists and recovery"),
            Self::Browser => tr("Browser profile and private network access"),
            Self::Providers => tr("Custom endpoints and environment variables"),
            Self::Workspace => tr("Repository discovery, shell environment and file limits"),
            Self::Limits => tr("Retries, timeouts and output limits"),
        }
    }
    /// A section whose page is the agent's own settings file, editable for any agent from here.
    fn agent_file(self) -> bool { matches!(self, Self::Chat | Self::Memory | Self::Safety | Self::Workspace | Self::Limits) }
    /// A section edited here for any agent: its settings file, its model, voice and providers
    /// files (agent_prefs), or its credential vault.
    fn in_place(self) -> bool { self.agent_file() || matches!(self, Self::Model | Self::Voice | Self::Providers | Self::Browser) }
    /// The app Settings page a section draws in place, when it has one.
    fn page(self) -> Option<super::settings::View> {
        use super::settings::View;
        Some(match self {
            Self::Model => View::Models, Self::Chat => View::Chat, Self::Memory => View::Memory, Self::Voice => View::Voice,
            Self::Safety => View::Safety, Self::Browser => View::Vault, Self::Providers => View::CustomEndpoints,
            Self::Workspace => View::Workspace, Self::Limits => View::Advanced,
            _ => return None,
        })
    }
}

#[derive(Default)]
pub(super) struct State {
    list: Vec<Profile>, selected: Option<String>, creating: Option<String>, renaming: Option<String>, deleting: bool,
    soul: text_editor::Content, soul_saved: Option<String>, error: Option<String>, notice: Option<String>, search: String,
    /// The id the selected profile's folder recorded when it was loaded. Saving hands it back, so a
    /// profile deleted and created again while this page was open is refused instead of overwritten.
    selected_identity: Option<String>,
    settings: Option<Section>,
    /// Another agent whose settings pages are open here: its library and its settings.
    owner: Option<Owner>,
    // Only the open agent retains a settings page. A write may outlive it.
    pending_provider_saves: std::collections::BTreeMap<PathBuf, super::profile_settings::ProviderSave>,
    refreshing: Option<ContextRefresh>,
}

pub(super) struct Owner {
    name: String, pub(super) library: Option<mercury_library::Library>, pub(super) settings: super::profile_settings::State,
    /// Its model, voice and providers, read when one of those sections is first opened.
    prefs: Option<super::agent_prefs::State>,
}

impl State {
    fn open_agent(&mut self, name: String, library: mercury_library::Library) {
        if let Some(owner) = self.owner.take()
            && let (Some(previous), Some(save)) = (owner.library, owner.settings.memory_save)
        {
            self.pending_provider_saves.insert(previous.root().to_owned(), save);
        }
        let mut settings = super::profile_settings::State::load_for_agent(library.root());
        settings.memory_save = self.pending_provider_saves.remove(library.root());
        self.owner = Some(Owner { name, settings, library: Some(library), prefs: None });
    }

    /// Every agent (profile) on this machine, for the sidebar's machine card.
    pub(super) fn agents(&self) -> &[Profile] { &self.list }
    fn selected_profile(&self) -> Option<&Profile> {
        let name = self.selected.as_ref()?;
        self.list.iter().find(|profile| &profile.name == name)
    }
    /// The bot whose page is open in Agents.
    pub(super) fn selected_bot(&self) -> Option<&Profile> { self.selected_profile().filter(|p| p.is_bot) }
}

/// The profile this window runs (its data directory is `<root>/profiles/<name>`), else "default".
pub(super) fn current_name() -> String {
    mercury_engine::Session::default_dir().map(|home| mercury_library::profiles::name_for_home(&home).to_owned())
        .unwrap_or_else(|_| "default".into())
}

/// Whether this window's settings pages are drawing another agent's settings right now.
pub(super) fn owner_active(app: &Mercury) -> bool {
    app.screen == super::Screen::Profiles && app.profiles.settings.is_some_and(Section::in_place)
        && app.profiles.owner.as_ref().is_some_and(|owner| app.profiles.selected.as_deref() == Some(owner.name.as_str()))
}

pub(super) fn owner_settings(app: &Mercury) -> Option<&super::profile_settings::State> {
    owner_active(app).then(|| app.profiles.owner.as_ref().map(|owner| &owner.settings)).flatten()
}

/// Runs a settings change against the viewed agent's folder: its library and settings stand in for
/// this window's while the change runs, as upstream pins each write to the page's owner.
pub(super) fn with_owner(app: &mut Mercury, run: impl FnOnce(&mut Mercury) -> Task<Message>) -> Task<Message> {
    if !owner_active(app) { return run(app); }
    run_with_owner(app, run)
}

// A provider reply belongs to the state which sent it, even after navigation.
pub(super) fn settings_action(app: &mut Mercury, action: super::profile_settings::Action) -> Task<Message> {
    use super::profile_settings::{update, Action::*};
    let root = match &action {
        // A sent prompt belongs to the window's active private owner, never
        // to another agent whose preferences happen to be on screen.
        #[cfg(feature = "prompt-history")]
        Recall(_) => return update(app, action),
        MemoryProvidersLoaded(root, ..) | MemoryProviderSet(root, ..) => root,
        _ => return with_owner(app, |app| update(app, action)),
    };
    if app.library.as_ref().is_some_and(|lib| lib.root() == root) { return update(app, action); }
    if app.profiles.owner.as_ref().and_then(|o| o.library.as_ref()).is_some_and(|lib| lib.root() == root) {
        return run_with_owner(app, |app| update(app, action));
    }
    if let MemoryProviderSet(root, request, _) = action
        && app.profiles.pending_provider_saves.get(&root).is_some_and(|save| save.0 == request)
    {
        app.profiles.pending_provider_saves.remove(&root);
    }
    Task::none()
}

pub(super) fn using_owner_library(app: &Mercury) -> bool {
    app.profiles.owner.as_ref().is_some_and(|owner| owner.library.is_none())
}

fn run_with_owner(app: &mut Mercury, run: impl FnOnce(&mut Mercury) -> Task<Message>) -> Task<Message> {
    let Some(mut owner) = app.profiles.owner.take() else { return run(app) };
    std::mem::swap(&mut app.library, &mut owner.library);
    std::mem::swap(&mut app.profile_settings, &mut owner.settings);
    // A stand-in keeps the scope visible to the change (its gateway calls go to the owner's).
    app.profiles.owner = Some(Owner { name: owner.name.clone(), library: None, settings: Default::default(), prefs: None });
    let task = run(app);
    std::mem::swap(&mut app.library, &mut owner.library);
    std::mem::swap(&mut app.profile_settings, &mut owner.settings);
    app.profiles.owner = Some(owner);
    task
}

pub(super) fn can_refresh_instructions(app: &Mercury, profile: &Path) -> bool {
    if app.connections.config.mode != super::connections::Mode::Local || app.chat.is_remote()
        || !app.chat.ready || app.running || app.stopping || app.chat.submitting || !app.chat.pending_queue.is_empty()
        || app.profiles.refreshing.as_ref().is_some_and(|refresh| refresh.epoch == app.run_id)
    {
        return false;
    }
    let (Some(library), Some(current)) = (&app.library, &app.current) else { return false };
    if current.archived { return false; }
    let acting_profile = match current.bot.as_deref() {
        // Group session owners have no bot profile. The library validates bot names.
        Some(name) => library.bot_profile(name).ok(),
        None => Some(library.root().to_owned()),
    };
    acting_profile.as_deref() == Some(profile) && app.chat.connection().is_some()
}

pub(super) fn refresh_instructions(app: &mut Mercury, profile: PathBuf) -> Task<Message> {
    if !can_refresh_instructions(app, &profile) { return Task::none(); }
    let Some(connection) = app.chat.connection() else { return Task::none() };
    let target = ContextRefresh {
        root: app.library.as_ref().unwrap().root().to_owned(), profile,
        session: app.current.as_ref().unwrap().id.clone(), epoch: app.run_id,
    };
    app.profiles.refreshing = Some(target.clone());
    app.note(tr("Refreshing the current chat's instructions…"));
    let session = target.session.clone();
    Task::perform(async move {
        let result = connection.request("session.context.refresh", json!({"session_id":session})).await?;
        refresh_receipt(&session, result)
    }, move |result| Message::Profile(Action::ContextRefreshed(target.clone(), result)))
}

fn refresh_receipt(session: &str, result: Value) -> Result<Value, String> {
    if result["status"] != "refresh_pending" || result["session_id"].as_str() != Some(session) {
        return Err(tr("The chat did not acknowledge its context refresh.").into());
    }
    Ok(result)
}

fn open_section(app: &mut Mercury, section: Option<Section>) -> Task<Message> {
    app.profiles.settings = section;
    let viewed = app.profiles.selected.clone();
    if viewed.as_deref() == Some(current_name().as_str()) {
        return match section {
            Some(Section::Memory) => super::profile_settings::load_memory_providers(app),
            _ => Task::none(),
        };
    }
    let Some((section, name)) = section.filter(|s| s.in_place()).zip(viewed) else { return Task::none() };
    if app.profiles.owner.as_ref().is_none_or(|owner| owner.name != name) {
        let Some(path) = app.profiles.list.iter().find(|p| p.name == name).map(|p| p.path.clone()) else { return Task::none() };
        match mercury_library::Library::open(&path) {
            Ok(library) => app.profiles.open_agent(name, library),
            Err(error) => { app.profiles.error = Some(crate::tr_format!("Could not open {name}'s settings: {error:#}", "无法打开 {name} 的设置：{error:#}", "無法開啟 {name} 的設定：{error:#}")); return Task::none(); }
        }
    }
    match section {
        Section::Memory => return with_owner(app, super::profile_settings::load_memory_providers),
        Section::Browser => return with_owner(app, |app| super::vault::update(app, super::vault::Message::Refresh)),
        Section::Model | Section::Voice | Section::Providers => if let Some(owner) = app.profiles.owner.as_mut()
            && let Some(root) = owner.library.as_ref().map(|library| library.root().to_path_buf()) {
            // Read afresh each time a section opens, so its own window's changes show.
            owner.prefs = Some(super::agent_prefs::State::load(&root));
        },
        _ => {}
    }
    Task::none()
}

pub(super) fn window_command(path: &Path) -> std::io::Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.env("MERCURY_DATA_DIR", path);
    Ok(command)
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    match action {
        Action::ContextRefreshed(target, result) => {
            if app.profiles.refreshing.as_ref() != Some(&target) { return Task::none(); }
            app.profiles.refreshing = None;
            if target.epoch != app.run_id || app.library.as_ref().is_none_or(|library| library.root() != target.root)
                || app.current.as_ref().is_none_or(|current| current.id != target.session)
            {
                return Task::none();
            }
            let failed = result.is_err();
            let message = match result {
                Ok(_) => tr("Chat context refreshed. Its next message will use the saved instructions.").to_owned(),
                Err(error) => crate::tr_format!("Instructions saved, but the chat context could not be refreshed: {error}", "已保存指令，但无法刷新聊天上下文：{error}", "已儲存指令，但無法重新整理聊天上下文：{error}"),
            };
            if let Some(registry) = app.library.as_ref().and_then(|library| library.registry().ok())
                && app.profiles.selected.as_deref().and_then(|name| registry.profile_path(name).ok()).as_ref() == Some(&target.profile)
            {
                app.profiles.notice = Some(message.clone());
            }
            if failed { app.error(message); } else { app.note(message); }
            return Task::none();
        }
        Action::Settings(section) => return open_section(app, section),
        Action::Prefs(action) => {
            if let Some(prefs) = app.profiles.owner.as_mut().and_then(|owner| owner.prefs.as_mut()) { super::agent_prefs::update(prefs, action); }
            return Task::none();
        }
        Action::Elsewhere(section) => {
            use super::capabilities::{Action as Show, Page};
            let (screen, page) = match section {
                Section::Messaging => (super::Screen::Messaging, None),
                Section::Schedules => (super::Screen::Cron, None),
                Section::Skills => (super::Screen::Tools, Some(Page::Skills)),
                Section::Plugins => (super::Screen::Tools, Some(Page::Plugins)),
                Section::Connectors => (super::Screen::Tools, Some(Page::Connectors)),
                _ => (super::Screen::Tools, Some(Page::Toolsets)),
            };
            let opened = app.update(Message::Navigate(screen));
            return match page { Some(page) => Task::batch([opened, app.update(Message::Capability(Show::Show(page)))]), None => opened };
        }
        _ => {}
    }
    // A named profile's window manages its siblings from the shared registry, not its own folder.
    let Some(library) = app.library.as_ref().and_then(|library| library.registry().ok()) else { return Task::none() };
    let refresh_profile = if matches!(action, Action::SaveSoulAndRefresh) {
        let profile = app.profiles.selected.as_deref().and_then(|name| library.profile_path(name).ok());
        let Some(profile) = profile.filter(|profile| can_refresh_instructions(app, profile)) else { return Task::none() };
        Some(profile)
    } else { None };
    let state = &mut app.profiles;
    let select = |state: &mut State, name: String| {
        state.error = None;
        match library.profile_soul_snapshot(&name) {
            Ok((soul, identity)) => {
                state.soul = text_editor::Content::with_text(&soul);
                state.soul_saved = Some(soul);
                state.selected_identity = identity;
            }
            Err(error) => {
                state.soul = text_editor::Content::new();
                state.soul_saved = None;
                state.selected_identity = None;
                state.error = Some(format!("{error:#}"));
            }
        }
        state.selected = Some(name); state.renaming = None; state.deleting = false;
    };
    match action {
        Action::Refresh | Action::Settings(_) | Action::Elsewhere(_) | Action::Prefs(_) => {}
        Action::Search(v) => state.search = v,
        Action::Select(name) => { select(state, name); state.notice = None; state.settings = None; }
        Action::New => state.creating = Some(String::new()),
        Action::NewName(v) => state.creating = Some(v.to_lowercase()),
        Action::Cancel => { state.creating = None; state.renaming = None; state.deleting = false; }
        Action::Create => if let Some(name) = state.creating.clone() {
            match library.create_profile(name.trim()) { Ok(p) => { state.creating = None; select(state, p.name); state.notice = Some(tr("Profile created.").into()); } Err(e) => state.error = Some(format!("{e:#}")) }
        },
        Action::Rename => state.renaming = state.selected.clone(),
        Action::RenameValue(v) => state.renaming = Some(v.to_lowercase()),
        Action::RenameSave => if let (Some(from), Some(to)) = (state.selected.clone(), state.renaming.clone()) {
            match mercury_gateway::stock_plugins::rename_profile(&library, &from, to.trim()) {
                Ok(warning) => {
                    select(state, to.trim().to_owned());
                    state.notice = Some(warning.unwrap_or_else(|| tr("Renamed.").into()));
                }
                Err(e) => state.error = Some(format!("{e:#}")),
            }
        },
        Action::Delete => state.deleting = true,
        Action::ConfirmDelete => if let Some(name) = state.selected.clone() {
            state.deleting = false;
            match mercury_gateway::stock_plugins::delete_profile(&library, &name) {
                Ok(()) => {
                    state.selected = None;
                    state.error = None;
                    state.notice = Some(crate::tr_format!("Deleted {name}.", "已删除 {name}。", "已刪除 {name}。"));
                }
                Err(error) => state.error = Some(format!("{error:#}")),
            }
        },
        Action::Soul(edit) => if state.soul_saved.is_some() { state.soul.perform(edit); },
        Action::SaveSoul | Action::SaveSoulAndRefresh => if state.soul_saved.is_some() && let Some(name) = &state.selected {
            let text = state.soul.text();
            match library.save_profile_soul(name, &text, state.selected_identity.as_deref(), state.soul_saved.as_deref()) {
                Ok(()) => {
                    state.soul_saved = Some(text); state.error = None; state.notice = Some(tr(INSTRUCTION_SAVE_NOTICE).into());
                    if let Some(profile) = refresh_profile { return refresh_instructions(app, profile); }
                }
                Err(e) => { state.notice = None; state.error = Some(tr(&format!("{e:#}")).into()); }
            }
        },
        Action::Export => if let Some(name) = state.selected.clone() {
            match super::picker::choose(tr("Choose a folder for the profile archive"), true) {
                Ok(Some(dir)) => { let dest = dir.join(format!("{name}.mercury-profile.tar.gz"));
                    match library.export_profile(&name, &dest) { Ok(()) => state.notice = Some(crate::tr_format!("Exported to {}", "已导出至 {}", "已匯出至 {}", dest.display())), Err(e) => state.error = Some(format!("{e:#}")) } }
                Ok(None) => {}
                Err(e) => state.error = Some(e),
            }
        },
        Action::Import => match super::picker::choose(tr("Choose a profile archive (.tar.gz)"), false) {
            Ok(Some(file)) => match library.import_profile(&file) { Ok(name) => { select(state, name.clone()); state.notice = Some(crate::tr_format!("Imported {name}.", "已导入 {name}。", "已匯入 {name}。")); } Err(e) => state.error = Some(format!("{e:#}")) },
            Ok(None) => {}
            Err(e) => state.error = Some(e),
        },
        Action::Open(name) => match library.profile_path(&name) {
            Ok(path) => match window_command(&path).and_then(|mut command| command.spawn()) {
                Ok(_) => state.notice = Some(crate::tr_format!("Opened {name} in a new window.", "已在新窗口中打开 {name}。", "已在新視窗中開啟 {name}。")),
                Err(e) => state.error = Some(crate::tr_format!("Could not open a window: {e}", "无法打开窗口：{e}", "無法開啟視窗：{e}")),
            },
            Err(e) => state.error = Some(format!("{e:#}")),
        },
        Action::ContextRefreshed(..) => unreachable!("context results are handled before profile edits"),
    }
    state.list = library.profiles().unwrap_or_default();
    if state.selected.is_none() && let Some(first) = state.list.first().map(|p| p.name.clone()) { select(state, first); }
    Task::none()
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.profiles; let p = ui::palette(app.dark);
    let act = Message::Profile;
    let current = current_name();
    let q = state.search.to_lowercase();
    let plural = crate::i18n::plural(state.list.len());
    let mut list = column![
        row![text(crate::tr_format!("{} profile{plural}", "{} 个配置", "{} 個設定檔", state.list.len())).size(12).color(p.muted), Space::new().width(Fill),
            button(text(tr("Import…")).size(11)).style(ui::quiet_button).on_press(act(Action::Import))].align_y(Alignment::Center),
        text_input(tr("Search profiles..."), &state.search).on_input(move |v| act(Action::Search(v))).size(13).padding([6, 9]),
    ].spacing(8);
    for profile in state.list.iter().filter(|p| q.is_empty() || p.name.contains(&q)) {
        let selected = state.selected.as_deref() == Some(profile.name.as_str());
        let mut label = row![ui::icon(if profile.is_bot { "hubot" } else { "account" }, 14, p.muted), text(profile.name.clone()).size(13)].spacing(8).align_y(Alignment::Center);
        if profile.name == current { label = label.push(text(tr("this window")).size(10).color(p.accent)); }
        if profile.delete_incomplete { label = label.push(text(tr("Delete incomplete")).size(10).color(damaged_red())); }
        list = list.push(button(label).width(Fill).padding([6, 8]).on_press(act(Action::Select(profile.name.clone())))
            .style(move |t, s| { let mut st = ui::quiet_button(t, s); if selected { st.background = Some(Color { a: 0.08, ..p.accent }.into()); } st }));
    }
    list = match &state.creating {
        Some(name) => list.push(column![crate::wayland::ime_input(text_input("new-profile", name).on_input(move |v| act(Action::NewName(v))).on_submit(act(Action::Create)).size(13).padding([6, 9])),
            text(tr("Lowercase letters, digits, hyphens, and underscores.")).size(11).color(p.muted),
            row![Space::new().width(Fill), button(text(tr("Cancel")).size(11)).style(ui::quiet_button).on_press(act(Action::Cancel)), button(text(tr("Create")).size(11)).padding([4, 10]).on_press(act(Action::Create))].spacing(6)].spacing(6)),
        None => list.push(button(row![ui::icon("add", 12, p.muted), text(tr("New profile")).size(12)].spacing(6).align_y(Alignment::Center)).style(ui::quiet_button).on_press(act(Action::New))),
    };
    let detail: Element<'_, Message> = match state.selected_profile() {
        None => container(text(tr("Select a profile")).size(13).color(p.muted)).center(Fill).into(),
        Some(profile) => {
            let mut head = row![text(profile.name.clone()).size(20).font(ui::medium())].spacing(8).align_y(Alignment::Center);
            if profile.is_default { head = head.push(container(text(tr("Default")).size(10).color(p.accent)).padding([2, 6]).style(move |_| ui::panel(Color { a: 0.1, ..p.accent }, 4.0, None))); }
            if profile.is_bot { head = head.push(text(tr("Bot")).size(11).color(p.muted)); }
            if profile.delete_incomplete { head = head.push(text(tr("Delete incomplete")).size(11).color(damaged_red())); }
            head = head.push(Space::new().width(Fill));
            if profile.name != current && !profile.delete_incomplete { head = head.push(button(text(crate::tr_format!("Switch to {}", "切换到 {}", "切換到 {}", profile.name)).size(12)).padding([6, 12]).on_press(act(Action::Open(profile.name.clone())))); }
            let facts = column![
                row![text(tr("Model")).size(12).color(p.muted).width(120), text(if profile.model.is_empty() { tr("Not set").to_owned() } else { profile.model.clone() }).size(12)],
                row![text(tr("Skills")).size(12).color(p.muted).width(120), text(profile.skill_count.to_string()).size(12)],
                row![text(tr("Sessions")).size(12).color(p.muted).width(120), text(profile.sessions.to_string()).size(12)],
                row![text(tr("Folder")).size(12).color(p.muted).width(120), text(profile.path.display().to_string()).size(11).font(iced::Font::MONOSPACE)],
            ].spacing(6);
            let dirty = soul_is_dirty(state.soul_saved.as_deref(), &state.soul.text());
            let soul = column![
                row![column![text("SOUL.md").size(13).font(ui::medium()), text(match state.soul_saved.as_deref() { None => tr("SOUL.md could not be loaded."), Some("") => tr("No SOUL.md yet — write the persona this profile always uses."), Some(_) => tr("The persona this profile always uses.") }).size(11).color(p.muted)].spacing(2).width(Fill),
                    text(if dirty { tr("Unsaved changes") } else { "" }).size(11).color(p.muted),
                    button(text(tr("Save SOUL.md")).size(12)).padding([5, 12]).on_press_maybe(dirty.then(|| act(Action::SaveSoul)))].spacing(10).align_y(Alignment::Center),
                text_editor(&state.soul).on_action(move |a| act(Action::Soul(a))).height(220).size(13).padding(10),
                text(tr(INSTRUCTION_SAVE_HINT)).size(12).color(p.muted),
                button(text(tr("Save and refresh current chat")).size(12)).padding([5, 12])
                    .on_press_maybe((state.soul_saved.is_some() && can_refresh_instructions(app, &profile.path)).then(|| act(Action::SaveSoulAndRefresh))),
            ].spacing(8);
            let (delete_prompt, delete_label, finish_label) = delete_copy(profile);
            let offered = lifecycle(profile);
            let mut actions = row![].spacing(8).align_y(Alignment::Center);
            if offered.export { actions = actions.push(button(text(tr("Export…")).size(12)).style(ui::quiet_button).on_press(act(Action::Export))); }
            if offered.rename {
                actions = match &state.renaming {
                    Some(v) => actions.push(crate::wayland::ime_input(text_input("new-name", v).on_input(move |v| act(Action::RenameValue(v))).on_submit(act(Action::RenameSave)).size(12).padding([4, 8]).width(180)))
                        .push(button(text(tr("Rename")).size(12)).padding([4, 10]).on_press(act(Action::RenameSave))).push(button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel))),
                    None => actions.push(button(text(tr("Rename…")).size(12)).style(ui::quiet_button).on_press(act(Action::Rename))),
                };
            }
            if offered.delete {
                actions = actions.push(Space::new().width(Fill));
                actions = if state.deleting { actions.push(text(delete_prompt).size(12).color(p.muted)).push(button(text(delete_label).size(12)).padding([4, 10]).on_press(act(Action::ConfirmDelete))).push(button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel))) }
                    else { actions.push(button(text(finish_label).size(12)).style(ui::quiet_button).on_press(act(Action::Delete))) };
            }
            let mut body = column![head, facts, soul, actions].spacing(18);
            if let Some(e) = &state.error { body = body.push(text(e.clone()).size(12).color(damaged_red())); }
            else if let Some(n) = &state.notice { body = body.push(text(n.clone()).size(12).color(p.muted)); }
            scrollable(container(body).padding([8, 24])).height(Fill).into()
        }
    };
    row![container(scrollable(list)).width(260).padding([8, 16]), container(Space::new().width(1).height(Fill)).style(move |_| iced::widget::container::Style { background: Some(p.border.into()), ..Default::default() }), container(detail).width(Fill)].height(Fill).into()
}

/// The redesign shows the panel's search once a roster this long needs it.
const PORTAL_SEARCH_FROM: usize = 9;

/// The Agents page panel's list (directory.tsx AgentRows): "N AGENTS", then one row per agent
/// with its tile, name and a DEFAULT chip; creating a profile opens its name field here.
pub(super) fn portal_list(app: &Mercury) -> Element<'_, Message> {
    use super::portal_shell::{caption, mono, roles};
    let state = &app.profiles; let dark = app.dark; let act = Message::Profile;
    if let (Some(section), Some(profile)) = (state.settings, state.selected_profile()) {
        return settings_menu(profile, section, dark);
    }
    let mut list = column![].spacing(2);
    if let Some(name) = &state.creating {
        list = list.push(column![
            crate::wayland::ime_input(text_input("new-agent", name).on_input(move |v| act(Action::NewName(v))).on_submit(act(Action::Create)).size(13).padding([8, 10])),
            text(tr("Lowercase letters, digits, hyphens, and underscores.")).size(11).color(roles::ink(dark, 0.5)),
            row![Space::new().width(Fill), button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel)),
                button(text(tr("Create")).size(12)).padding([5, 12]).on_press(act(Action::Create))].spacing(6),
        ].spacing(6).padding(iced::Padding { bottom: 14.0, ..iced::Padding::ZERO }));
    }
    if state.list.len() >= PORTAL_SEARCH_FROM {
        list = list.push(container(text_input(tr("Search agents"), &state.search).on_input(move |v| act(Action::Search(v))).size(13).padding([8, 10]))
            .padding(iced::Padding { bottom: 10.0, ..iced::Padding::ZERO }));
    }
    let q = state.search.to_lowercase();
    let shown: Vec<_> = state.list.iter().filter(|p| q.is_empty() || p.name.contains(&q)).collect();
    let plural = crate::i18n::plural(shown.len());
    list = list.push(container(text(caption(&crate::tr_format!("{} agent{plural}", "{} 个智能体", "{} 個代理程式", shown.len())))
        .size(10).font(mono()).color(roles::ink(dark, 0.45))).padding(iced::Padding { top: 0.0, right: 10.0, bottom: 6.0, left: 10.0 }));
    for profile in shown {
        let selected = state.selected.as_deref() == Some(profile.name.as_str());
        let ink = roles::ink(dark, if selected { 1.0 } else { 0.78 });
        let mut row = row![agent_tile(&profile.name, 22.0, dark), text(profile.name.clone()).size(13).font(if selected { ui::medium() } else { crate::appearance::font() }).color(ink).width(Fill)]
            .spacing(10).align_y(Alignment::Center);
        if profile.is_default { row = row.push(default_chip(dark)); }
        if profile.delete_incomplete { row = row.push(text(tr("Delete incomplete")).size(10).color(roles::danger(dark))); }
        list = list.push(button(container(row).center_y(Fill)).height(40).padding([0, 10]).width(Fill).on_press(act(Action::Select(profile.name.clone())))
            .style(move |_, status| button::Style {
                background: (selected || matches!(status, button::Status::Hovered)).then(|| roles::ink(dark, if selected { 0.05 } else { 0.03 }).into()),
                text_color: ink, border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }));
    }
    list.into()
}

/// The agent's Settings tab trades the panel's agent list for this agent's settings menu
/// (settings-panel.tsx): Back to agents, the agent, then its sections under their groups.
fn settings_menu<'a>(profile: &Profile, section: Section, dark: bool) -> Element<'a, Message> {
    use super::portal_shell::{caption, mono, roles};
    let act = Message::Profile;
    let back = button(row![text("←").size(13), text(tr("Back to agents")).size(13)].spacing(8).align_y(Alignment::Center))
        .padding([6, 10]).on_press(act(Action::Settings(None)))
        .style(move |_, status| button::Style { background: matches!(status, button::Status::Hovered).then(|| roles::ink(dark, 0.04).into()),
            text_color: roles::ink(dark, 0.7), border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() });
    let mut agent = row![agent_tile(&profile.name, 22.0, dark), text(profile.name.clone()).size(13).font(ui::medium()).width(Fill)].spacing(10).align_y(Alignment::Center);
    if profile.is_default { agent = agent.push(default_chip(dark)); }
    let mut menu = column![back, container(agent).padding([8, 10])].spacing(4);
    for (group, sections) in GROUPS {
        menu = menu.push(container(text(caption(tr(group))).size(10).font(mono()).color(roles::ink(dark, 0.45)))
            .padding(iced::Padding { top: 14.0, right: 10.0, bottom: 4.0, left: 10.0 }));
        for &item in sections {
            let selected = item == section;
            let ink = roles::ink(dark, if selected { 1.0 } else { 0.78 });
            let mut line = row![text(item.label()).size(13).font(if selected { ui::medium() } else { crate::appearance::font() }).width(Fill)].align_y(Alignment::Center);
            if item.page().is_none() && !matches!(item, Section::General | Section::Instructions) {
                line = line.push(ui::icon("link-external", 11, roles::ink(dark, 0.4)));
            }
            menu = menu.push(button(container(line).center_y(Fill)).height(36).padding([0, 10]).width(Fill).on_press(act(Action::Settings(Some(item))))
                .style(move |_, status| button::Style {
                    background: (selected || matches!(status, button::Status::Hovered)).then(|| roles::ink(dark, if selected { 0.05 } else { 0.03 }).into()),
                    text_color: ink, border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }));
        }
    }
    menu.into()
}

/// The Agents stage (agent-settings/index.tsx): the header with the agent's tile, its machine and
/// folder, Open chat and the tab bar, then the overview: what it runs and its SOUL.md.
pub(super) fn portal_stage<'a>(app: &'a Mercury) -> Element<'a, Message> {
    use super::portal_shell::{mono, page_tabs, roles};
    let state = &app.profiles; let dark = app.dark; let act = Message::Profile;
    let Some(profile) = state.selected_profile() else {
        return column![super::portal_shell::page_header(tr("Agents"), Some(tr("Each one is its own Mercury: own keys, own memory, own sessions.").into()), None, dark),
            container(text(tr("Pick an agent")).size(15).color(roles::ink(dark, 0.6))).center(Fill)].into();
    };
    let current = current_name();
    let this_window = profile.name == current;
    let connected = app.library.is_some() && app.chat.ready;
    let mut meta = row![
        container(Space::new().width(6).height(6)).style(move |_| ui::panel(if connected { roles::online(dark) } else { roles::ink(dark, 0.4) }, 3.0, None)),
        text(tr("This device")).size(13).color(roles::ink(dark, 0.7)),
        text(ui::short(&profile.path.display().to_string(), 56)).size(12).font(mono()).color(roles::ink(dark, 0.45)),
    ].spacing(8).align_y(Alignment::Center);
    if profile.is_default { meta = meta.push(default_chip(dark)); }
    if profile.is_bot { meta = meta.push(text(tr("Bot")).size(12).color(roles::ink(dark, 0.55))); }
    if profile.delete_incomplete { meta = meta.push(text(tr("Delete incomplete")).size(12).color(roles::danger(dark))); }
    let open = if profile.delete_incomplete { None } else if this_window { Some(Message::Navigate(super::Screen::Chat)) } else { Some(act(Action::Open(profile.name.clone()))) };
    let brand = super::shell_art::accent().fill();
    let open_chat = button(container(text(if this_window { tr("Open chat") } else { tr("Open in its window") }).size(14).font(ui::medium())).center_y(Fill))
        .height(40).padding([0, 16]).on_press_maybe(open)
        .style(move |_, status| button::Style { background: Some((if matches!(status, button::Status::Hovered) { roles::over(dark, brand, 0.85) } else { brand }).into()),
            text_color: Color::WHITE, border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() });
    let mut actions = row![open_chat].spacing(8).align_y(Alignment::Center);
    for (glyph, label, action) in stage_actions(profile) { actions = actions.push(icon_button(glyph, label, Some(act(action)), dark)); }
    let titles = column![text(profile.name.clone()).size(40).font(crate::appearance::DISPLAY_FONT).line_height(1.1), meta].spacing(8).width(Fill);
    let header = row![agent_tile(&profile.name, 56.0, dark), titles, actions].spacing(18).align_y(Alignment::Center);
    let tabs = page_tabs(vec![
        (tr("Overview"), None, Some(act(Action::Settings(None))), state.settings.is_none()),
        (tr("Settings"), None, Some(act(Action::Settings(Some(state.settings.unwrap_or(Section::General))))), state.settings.is_some()),
    ], dark);
    let page = |body: Element<'a, Message>| -> Element<'a, Message> {
        column![container(header).padding(iced::Padding { top: 18.0, bottom: 24.0, ..iced::Padding::ZERO }), tabs, Space::new().height(28), body].into()
    };
    if let Some(section) = state.settings {
        return page(settings_body(app, profile, section, this_window));
    }

    let fact = |label: &'static str, value: String| column![text(super::portal_shell::caption(label)).size(10).font(mono()).color(roles::ink(dark, 0.45)), text(value).size(15)].spacing(6).width(Fill);
    let facts = row![
        fact(tr("Model"), if profile.model.is_empty() { tr("Not set").to_owned() } else { profile.model.clone() }),
        fact(tr("Skills"), profile.skill_count.to_string()),
        fact(tr("Sessions"), profile.sessions.to_string()),
    ].spacing(16);
    let facts = container(facts).padding([16, 18]).width(Fill).style(move |_| ui::panel(roles::ink(dark, 0.03), 9.0, Some(roles::ink(dark, 0.07))));
    let soul = soul_editor(app, dark);
    let mut body = column![facts].spacing(28);
    if profile.delete_incomplete {
        let (_, _, finish_label) = delete_copy(profile);
        body = body.push(row![text(crate::tr_format!("Deleting {} did not finish; its remaining files are preserved.", "未能完全删除 {}，剩余文件已保留。", "未能完全刪除 {}，剩余檔案已保留。", profile.name)).size(13).color(roles::danger(dark)).width(Fill),
            button(text(finish_label).size(12)).padding([4, 10]).on_press(act(Action::Delete))].spacing(8).align_y(Alignment::Center));
    }
    if profile.is_bot { body = body.push(super::bot_screen::hero(app, &profile.name, &profile.path)); }
    let mut body = body.push(soul);
    if let Some(name) = &state.renaming {
        body = body.push(row![crate::wayland::ime_input(text_input("new-name", name).on_input(move |v| act(Action::RenameValue(v))).on_submit(act(Action::RenameSave)).size(13).padding([8, 10]).width(240)),
            button(text(tr("Rename")).size(12)).padding([6, 12]).on_press(act(Action::RenameSave)), button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel))].spacing(8).align_y(Alignment::Center));
    }
    if state.deleting {
        let (prompt, label, _) = delete_copy(profile);
        body = body.push(row![text(prompt).size(13).color(roles::ink(dark, 0.7)).width(Fill),
            button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel)),
            button(text(label).size(12)).padding([6, 12]).style(button::danger).on_press(act(Action::ConfirmDelete))].spacing(8).align_y(Alignment::Center));
    }
    if let Some(e) = &state.error { body = body.push(text(e.clone()).size(13).color(roles::danger(dark))); }
    else if let Some(n) = &state.notice { body = body.push(text(n.clone()).size(13).color(roles::ink(dark, 0.55))); }
    page(scrollable(body).height(Fill).into())
}

/// The lifecycle actions a profile offers, shared by the classic shell and the agents page so an
/// unfinished deletion keeps its one recovery action wherever the profile is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lifecycle { pub export: bool, pub rename: bool, pub delete: bool }

/// A default profile offers none of them; a bot is renamed and deleted from the Bots page; and an
/// unfinished deletion offers only the finish, never export or rename of the preserved files.
pub(super) fn lifecycle(profile: &Profile) -> Lifecycle {
    if profile.is_default { return Lifecycle { export: false, rename: false, delete: false }; }
    if profile.delete_incomplete { return Lifecycle { export: false, rename: false, delete: true }; }
    Lifecycle { export: true, rename: !profile.is_bot, delete: !profile.is_bot }
}

/// The stage header's lifecycle icons, in drawing order, as (glyph, label, action). Keep the guard
/// here and not in the view: each icon's label lives in a tooltip, which a rendered-text walk cannot
/// see, so only a planned row can be asserted for the profile it is offered to.
pub(super) fn stage_actions(profile: &Profile) -> Vec<(&'static str, &'static str, Action)> {
    let offered = lifecycle(profile);
    let mut actions = Vec::new();
    if offered.export { actions.push(("\u{eac3}", tr("Export"), Action::Export)); }
    if offered.rename { actions.push(("\u{ea73}", tr("Rename"), Action::Rename)); }
    if offered.delete { actions.push(("\u{ea81}", if profile.delete_incomplete { tr("Finish delete") } else { tr("Delete") }, Action::Delete)); }
    actions
}

/// The danger red the classic shell draws a failed or unfinished profile operation in.
pub(super) fn damaged_red() -> Color { Color::from_rgb8(0xd1, 0x43, 0x43) }

/// The delete wording for a profile: finishing a deletion that did not finish says so, instead of
/// offering the ordinary delete over files that are still there.
pub(super) fn delete_copy(profile: &Profile) -> (String, &'static str, &'static str) {
    if profile.delete_incomplete {
        (crate::tr_format!("Finish deleting {} and everything left in it?", "继续删除 {} 及其所有剩余内容？", "繼續刪除 {} 及其所有剩余內容？", profile.name), tr("Finish delete"), tr("Finish delete\u{2026}"))
    } else {
        (crate::tr_format!("Delete {} and everything in it?", "删除 {} 及其全部内容？", "刪除 {} 及其全部內容？", profile.name), tr("Delete"), tr("Delete\u{2026}"))
    }
}

/// Whether the editor holds text its profile does not have yet. A profile whose SOUL could not be
/// loaded offers no save, so `None` is never dirty.
fn soul_is_dirty(saved: Option<&str>, text: &str) -> bool { saved.is_some_and(|saved| text != saved) }

/// SOUL.md, with Save while it has unsaved changes.
fn soul_editor(app: &Mercury, dark: bool) -> Element<'_, Message> {
    use super::portal_shell::roles;
    let state = &app.profiles;
    let act = Message::Profile;
    let dirty = soul_is_dirty(state.soul_saved.as_deref(), &state.soul.text());
    let profile = state.selected_profile();
    column![
        row![column![text("SOUL.md").size(15).font(ui::medium()), text(match state.soul_saved.as_deref() { None => tr("SOUL.md could not be loaded."), Some("") => tr("No SOUL.md yet: write the persona this agent always uses."), Some(_) => tr("The persona this agent always uses.") }).size(13).color(roles::ink(dark, 0.55))].spacing(4).width(Fill),
            text(if dirty { tr("Unsaved changes") } else { "" }).size(12).color(roles::ink(dark, 0.5)),
            button(container(text(tr("Save")).size(13).font(ui::medium())).center_y(Fill)).height(32).padding([0, 14]).on_press_maybe(dirty.then(|| act(Action::SaveSoul)))
                .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.10 } else { 0.06 }).into()),
                    text_color: roles::ink(dark, if dirty { 1.0 } else { 0.4 }), border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() })]
            .spacing(12).align_y(Alignment::Center),
        text_editor(&state.soul).on_action(move |a| act(Action::Soul(a))).height(240).size(14).padding(14)
            .style(move |theme, status| { let mut style = text_editor::default(theme, status); style.background = roles::ink(dark, 0.03).into();
                style.border = iced::Border { radius: 9.0.into(), color: roles::ink(dark, 0.08), width: 1.0 }; style }),
        text(tr(INSTRUCTION_SAVE_HINT)).size(12).color(roles::ink(dark, 0.55)),
        button(text(tr("Save and refresh current chat")).size(13)).padding([6, 12]).style(ui::quiet_button)
            .on_press_maybe(profile.filter(|profile| state.soul_saved.is_some() && can_refresh_instructions(app, &profile.path)).map(|_| act(Action::SaveSoulAndRefresh))),
    ].spacing(12).into()
}

/// A Settings section: its title and line, then its page. For another agent, every config page
/// edits that agent's own files in place: its settings file through the swapped-in owner state,
/// its vault through its library, and its model, voice and providers through agent_prefs.
fn settings_body<'a>(app: &'a Mercury, profile: &'a Profile, section: Section, this_window: bool) -> Element<'a, Message> {
    use super::portal_shell::roles;
    let dark = app.dark; let act = Message::Profile;
    let head = column![text(section.label()).size(22).font(ui::medium()), text(section.summary()).size(13).color(roles::ink(dark, 0.55))].spacing(4);
    let secondary = move |label: &'a str, message: Message| button(container(text(label).size(13).font(ui::medium())).center_y(Fill)).height(32).padding([0, 14]).on_press(message)
        .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.10 } else { 0.06 }).into()),
            text_color: roles::ink(dark, 0.95), border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() });
    let body: Element<'a, Message> = match section {
        Section::General => {
            let line = |label: &'static str, value: String| super::settings::card_row_owned(label.into(), value, Space::new().into(), dark);
            let mut rows = vec![
                line(tr("Name"), profile.name.clone()),
                line(tr("Folder"), ui::short(&profile.path.display().to_string(), 64)),
                line(tr("Default agent"), if profile.is_default { tr("Yes: new windows open this agent").into() } else { tr("No").into() }),
                line(tr("Model"), if profile.model.is_empty() { tr("Not set").into() } else { profile.model.clone() }),
            ];
            if !profile.is_default {
                let offered = lifecycle(profile);
                let mut actions = row![].spacing(8);
                if offered.export { actions = actions.push(secondary(tr("Export"), act(Action::Export))); }
                if offered.rename { actions = actions.push(secondary(tr("Rename"), act(Action::Rename))); }
                if offered.delete {
                    let label = if profile.delete_incomplete { tr("Finish delete") } else { tr("Delete") };
                    actions = actions.push(secondary(label, act(Action::Delete)));
                }
                rows.push(super::settings::card_row(tr("Manage"), tr("Export a copy, rename it or delete it."), actions.into(), dark));
            }
            let mut body = column![super::settings::card(rows, dark)].spacing(16);
            let state = &app.profiles;
            if let Some(name) = &state.renaming {
                body = body.push(row![crate::wayland::ime_input(text_input("new-name", name).on_input(move |v| act(Action::RenameValue(v))).on_submit(act(Action::RenameSave)).size(13).padding([8, 10]).width(240)),
                    button(text(tr("Rename")).size(12)).padding([6, 12]).on_press(act(Action::RenameSave)), button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel))].spacing(8).align_y(Alignment::Center));
            }
            if state.deleting {
                let (prompt, label, _) = delete_copy(profile);
                body = body.push(row![text(prompt).size(13).color(roles::ink(dark, 0.7)).width(Fill),
                    button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(act(Action::Cancel)),
                    button(text(label).size(12)).padding([6, 12]).style(button::danger).on_press(act(Action::ConfirmDelete))].spacing(8).align_y(Alignment::Center));
            }
            if let Some(e) = &state.error { body = body.push(text(e.clone()).size(13).color(roles::danger(dark))); }
            else if let Some(n) = &state.notice { body = body.push(text(n.clone()).size(13).color(roles::ink(dark, 0.55))); }
            scrollable(body).height(Fill).into()
        }
        Section::Instructions => {
            let mut body = column![soul_editor(app, dark)].spacing(12);
            if let Some(error) = &app.profiles.error { body = body.push(text(error).size(12).color(roles::danger(dark))); }
            else if let Some(notice) = &app.profiles.notice { body = body.push(text(notice).size(12).color(roles::ink(dark, 0.55))); }
            scrollable(body).height(Fill).into()
        }
        Section::Model | Section::Voice | Section::Providers if !this_window => {
            let note = text(crate::tr_format!("Saved to {}'s own settings; it uses them from its next chat.", "已保存至 {} 的独立设置，将从下一次聊天起使用。", "已儲存至 {} 的獨立設定，將從下一次聊天起使用。", profile.name)).size(12).color(roles::ink(dark, 0.5));
            let prefs = app.profiles.owner.as_ref().filter(|owner| owner.name == profile.name).and_then(|owner| owner.prefs.as_ref());
            let page = match (prefs, section) {
                (None, _) => text(crate::tr_format!("{}'s settings could not be read.", "无法读取 {} 的设置。", "無法讀取 {} 的設定。", profile.name)).size(14).color(roles::ink(dark, 0.7)).into(),
                (Some(prefs), Section::Model) => super::agent_prefs::model_view(prefs, dark),
                (Some(prefs), Section::Voice) => super::agent_prefs::voice_view(prefs, dark),
                (Some(prefs), _) => super::agent_prefs::providers_view(prefs, dark),
            };
            column![note, page].spacing(10).into()
        }
        _ => match section.page() {
            Some(view) => {
                let page = super::settings::page(app, view, false).1;
                if this_window { page } else {
                    column![text(crate::tr_format!("Saved to {}'s own settings; it uses them from its next chat.", "已保存至 {} 的独立设置，将从下一次聊天起使用。", "已儲存至 {} 的獨立設定，將從下一次聊天起使用。", profile.name)).size(12).color(roles::ink(dark, 0.5)), page].spacing(10).into()
                }
            }
            None => column![
                text(crate::tr_format!("{} has its own page; it shows this agent's {}.", "{} 有独立页面，可在那里查看此智能体的{}。", "{} 有獨立頁面，可在那裡檢視此代理程式的{}。", match section {
                    Section::Messaging => tr("Messaging"), Section::Schedules => tr("Routines"), _ => tr("Capabilities") }, section.label().to_lowercase())).size(14).color(roles::ink(dark, 0.7)),
                row![secondary(tr("Open"), act(Action::Elsewhere(section)))],
            ].spacing(12).into(),
        },
    };
    column![head, Space::new().height(20), container(body).height(Fill)].into()
}

/// An agent's tile (FigmaAgentIcon): the robot glyph on its tint; the brand for this window's
/// agent, violet for the others.
fn agent_tile<'a>(name: &str, size: f32, dark: bool) -> Element<'a, Message> {
    use super::portal_shell::roles;
    let tint = if name == current_name() { super::shell_art::accent().fill() } else { Color::from_rgb8(0x7c, 0x3a, 0xed) };
    let (fill, glyph) = if size > 30.0 { (roles::over(dark, tint, 0.30), tint) } else { (tint, Color::WHITE) };
    container(ui::icon("robot", (size * 0.55) as u16, glyph)).width(size).height(size).center_x(size).center_y(size)
        .style(move |_| ui::panel(fill, if size > 30.0 { 12.0 } else { 5.0 }, None)).into()
}

/// The DEFAULT chip (agent-management-default): mono caption on a faint fill.
fn default_chip<'a>(dark: bool) -> Element<'a, Message> {
    use super::portal_shell::{mono, roles};
    container(text(tr("DEFAULT")).size(10).font(mono()).color(roles::ink(dark, 0.6))).padding([2, 6]).style(move |_| ui::panel(roles::ink(dark, 0.07), 3.0, None)).into()
}

/// A 32px secondary icon button with its tooltip.
fn icon_button<'a>(glyph: &'static str, label: &'a str, message: Option<Message>, dark: bool) -> Element<'a, Message> {
    use super::portal_shell::roles;
    iced::widget::tooltip(button(container(text(glyph).font(iced::Font::with_name("codicon")).size(15).color(roles::ink(dark, 0.7))).center_x(32).center_y(32))
        .width(32).height(32).padding(0).on_press_maybe(message)
        .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.10 } else { 0.05 }).into()),
            border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }),
        text(label).size(11), iced::widget::tooltip::Position::Bottom).into()
}

#[test]
fn the_soul_editor_loads_and_saves_a_named_profile() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let library = app.library.as_ref().unwrap().registry().unwrap();
        let profile = library.create_profile("writing").unwrap();
        let act = Message::Profile;
        let _ = app.update(act(Action::Select(profile.name.clone())));
        let identity = mercury_library::Library::open(&profile.path).unwrap().identity().unwrap().to_owned();
        assert_eq!(app.profiles.selected_identity.as_deref(), Some(identity.as_str()));
        let save = |app: &Mercury| crate::interaction_tests::click_label(soul_editor(app, false), "Save")
            .into_iter().find(|message| matches!(message, Message::Profile(Action::SaveSoul)));
        assert!(save(&app).is_none(), "a clean editor does not offer Save");
        let edit = text_editor::Edit::Paste(std::sync::Arc::new("Write concise summaries.".into()));
        let _ = app.update(act(Action::Soul(text_editor::Action::Edit(edit))));
        let _ = app.update(save(&app).expect("an edited persona can be saved"));
        assert!(save(&app).is_none(), "saving returns the editor to its clean state");
        let (soul, saved_identity) = library.profile_soul_snapshot(&profile.name).unwrap();
        assert_eq!(soul.trim(), "Write concise summaries.");
        assert_eq!(saved_identity, Some(identity));
        assert!(app.profiles.error.is_none());
    });
}
#[cfg(all(test, feature = "prompt-history"))]
pub(crate) fn show_other_agent_settings(app: &mut Mercury, library: mercury_library::Library) {
    app.screen = super::Screen::Profiles;
    app.profiles.open_agent("other".into(), library);
    app.profiles.selected = Some("other".into());
    app.profiles.settings = Some(Section::Model);
}

#[cfg(test)]
pub(crate) mod tests;
