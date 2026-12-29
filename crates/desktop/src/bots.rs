//! Bot Mode screens: port of plugins/mercury-bots roster pane, create dialog
//! and edit-profile dialog; the open bot's Screen card heads the roster (`bot_screen`). A bot row always opens that bot's
//! canonical "Bot Chat" (resolved by name in the library, every time).
use crate::i18n::tr;
use super::{Mercury, Message, Screen, ui};
use crate::appearance::text;
use mercury_library::Bot;
use iced::{Alignment, Border, Color, Element, Fill, Task,
    widget::{Space, button, column, container, row, rule, scrollable, text_editor, text_input}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub(super) enum Action {
    Roster(bool), Open(String), New, Edit(String), Cancel,
    Name(String), Description(String), Emoji(String), Soul(text_editor::Action),
    Save, SaveAndRefresh, Delete(String), ConfirmDelete, DeleteDone(String, std::path::PathBuf, Result<serde_json::Value, String>), Menu, Toasts,
    // Roster sections (user-sections.ts)
    NewSection(Option<String>), RenameSection(String), SectionName(String), SaveSection, DeleteSection(String),
    MoveSection(String, i32), RowMenu(String), MoveTo(String, Option<String>), SectionMenu(String),
    // Group chats
    NewGroup, GroupName(String), GroupMember(String, bool), SaveGroup, OpenGroup(String, Option<String>), DeleteGroup(String, Option<String>),
    EditGroup(String, Option<String>), RemoteRefresh, RemoteLoaded(String, u64, u64, bool, Result<Value,String>), RemoteGroupsLoaded(String, u64, u64, Result<GroupListing,String>),
    RemoteOpened(String, String, Option<String>, u64, u64, bool, String, Result<Value,String>), RemoteSaved(String, u64, u64, bool, String, Result<Value,String>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteBot { id:String, name:String, display_name:String, #[serde(default)] emoji:String, #[serde(default)] description:String }
#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteMember { id:String, display_name:String }
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct RemoteGroup { id:String, name:String, #[serde(default)] members:Vec<RemoteMember>,
    /// The profile that stores this group in a host-wide listing.
    #[serde(default)] profile:Option<String>,
    /// That profile's stable id, so two groups with one name stay apart.
    #[serde(default)] profile_id:Option<String> }
impl RemoteGroup {
    fn profile_key(&self)->String { self.profile.clone().unwrap_or_default() }
    fn identity(&self)->String { format!("{}::{}", self.profile_id.as_deref().or(self.profile.as_deref()).unwrap_or(""), self.id) }
}

/// A group's identity: its id is only unique inside the profile that stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GroupKey { id:String, profile:Option<String> }
impl GroupKey {
    fn owns(&self, active:Option<&str>)->bool { owns_profile(self.profile.as_deref(), active) }
}

/// One `groups.list_all` page.
#[derive(Default, Deserialize)]
struct HostPage { groups:Vec<RemoteGroup>, #[serde(default)] next_offset:Option<usize>, #[serde(default)] unread_profiles:Vec<String> }

/// What the roster listing came back as.
#[derive(Clone, Debug)]
pub(super) enum GroupListing {
    /// Every served profile, with the profiles whose store could not be read.
    Host { rows: Vec<RemoteGroup>, unread: Vec<String> },
    /// The caller's own profile, from a gateway without the host inventory.
    Scoped(Vec<RemoteGroup>),
}

/// A user-made roster section; bots are assigned by name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Section { pub id: String, pub name: String }

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Preferences { activity_toasts: Option<bool>, sections: Vec<Section>, assigned: std::collections::BTreeMap<String, String> }

/// The New / Rename section dialog: (section being renamed, name, bot to file into it).
struct SectionDialog { renaming: Option<String>, name: String, bot: Option<String> }

#[derive(Default)]
pub(super) struct State {
    /// The sidebar shows the bot roster instead of sessions.
    pub roster: bool,
    pub bots: Vec<Bot>,
    form: Option<Form>,
    deleting: Option<String>,
    error: Option<String>,
    /// The "+" dropdown in the roster header.
    menu: bool,
    /// Bot activity notifications (the bell toggle). Persisted per library.
    pub toasts: bool,
    sections: Vec<Section>,
    assigned: std::collections::BTreeMap<String, String>,
    dialog: Option<SectionDialog>,
    row_menu: Option<String>,
    section_menu: Option<String>,
    pub groups: Vec<mercury_library::Group>,
    group_form: Option<(String, std::collections::BTreeSet<String>)>,
    remote_key: String, remote_revision:u64, remote_open:u64, remote_write:u64,
    remote_bots:Vec<RemoteBot>, remote_groups:Vec<RemoteGroup>, remote_editing:Option<GroupKey>, remote_deleting:Option<GroupKey>, remote_busy:bool,
    /// The groups last seen on each profile; an unreadable store keeps its rows.
    remote_group_cache: std::collections::BTreeMap<String, Vec<RemoteGroup>>,
    /// Profiles whose store the last host listing could not read.
    remote_unread: Vec<String>,
}

struct Form { editing: Option<(mercury_library::RegisteredBot, String)>, name: String, description: String, emoji: String, soul: text_editor::Content }

impl Form {
    fn save(&self, library: &mercury_library::Library) -> anyhow::Result<Bot> {
        let soul = self.soul.text();
        match &self.editing {
            Some((original, saved)) => library.save_bot_edit(original, saved, &self.name, &self.description, &self.emoji, &soul),
            None => library.create_bot(&self.name, &self.description, &soul, &self.emoji),
        }
    }

    fn refresh_profile(&self, app: &Mercury) -> Option<std::path::PathBuf> {
        if self.name.trim().is_empty() {
            return None;
        }
        let (original, _) = self.editing.as_ref()?;
        let profile = app.library.as_ref()?.bot_profile(&original.bot.name).ok()?;
        super::profiles::can_refresh_instructions(app, &profile).then_some(profile)
    }
}

impl State {
    pub fn clear_remote(&mut self) {
        self.remote_key.clear(); self.remote_revision=self.remote_revision.wrapping_add(1); self.remote_open=self.remote_open.wrapping_add(1); self.remote_write=self.remote_write.wrapping_add(1);
        self.remote_bots.clear(); self.remote_groups.clear(); self.remote_group_cache.clear(); self.remote_unread.clear(); self.remote_editing=None; self.remote_deleting=None; self.remote_busy=false; self.group_form=None; self.deleting=None; self.error=None;
    }
    pub fn refresh(&mut self, library: Option<&mercury_library::Library>) {
        if let Some(library) = library {
            let prefs: Preferences = std::fs::read(library.root().join("bots-preferences.json")).ok()
                .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            self.toasts = prefs.activity_toasts.unwrap_or(true);
            self.sections = prefs.sections; self.assigned = prefs.assigned;
            match library.bots() { Ok(bots) => self.bots = bots, Err(e) => self.error = Some(crate::tr_format!("Could not read your bots: {e:#}", "无法读取机器人列表。{e:#}", "無法讀取機器人清單。{e:#}")) }
            match library.groups() { Ok(groups) => self.groups = groups, Err(e) => self.error = Some(crate::tr_format!("Could not read your group chats: {e:#}", "无法读取群聊列表。{e:#}", "無法讀取群組聊天清單。{e:#}")) }
        }
    }
    fn save(&self, library: &mercury_library::Library) -> Result<(), String> {
        let prefs = Preferences { activity_toasts: Some(self.toasts), sections: self.sections.clone(), assigned: self.assigned.clone() };
        std::fs::write(library.root().join("bots-preferences.json"), serde_json::to_vec_pretty(&prefs).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }
    /// The bot whose canonical chat is open, if any.
    pub fn active<'a>(&'a self, app: &'a Mercury) -> Option<&'a Bot> {
        let name = app.current.as_ref()?.bot.as_deref()?;
        self.bots.iter().find(|bot| bot.name == name)
    }
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let library = app.library.clone();
    let refresh_profile = if matches!(action, Action::SaveAndRefresh) {
        let Some(profile) = app.bots.form.as_ref().and_then(|form| form.refresh_profile(app)) else { return Task::none() };
        Some(profile)
    } else { None };
    let state = &mut app.bots;
    match action {
        Action::Roster(on) => {
            state.roster = on; state.menu = false; state.refresh(library.as_ref());
            if app.screen == Screen::Bots { app.screen = Screen::Chat; }
            if !on && app.current.as_ref().is_some_and(|c| c.bot.is_some()) { return app.update(Message::NewChat); }
        }
        Action::Open(name) => {
            let Some(library) = library else { return Task::none() };
            if app.running { state.error = Some(tr("Stop the current response before switching chats.").into()); return Task::none(); }
            match library.bot_chat(&name) {
                Ok(summary) => { state.error = None; app.banner = None; app.open_chat(summary); app.screen = Screen::Chat;
                    return iced::widget::operation::focus(super::COMPOSER_ID); }
                Err(e) => state.error = Some(crate::tr_format!("Could not open this bot's chat: {e:#}", "无法打开此机器人的聊天。{e:#}", "無法開啟此機器人的聊天。{e:#}")),
            }
        }
        Action::Menu => state.menu = !state.menu,
        Action::Toasts => {
            state.toasts = !state.toasts;
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(crate::tr_format!("Could not save the notification setting: {e}", "无法保存通知设置。{e}", "無法儲存通知設定。{e}")); }
        }
        Action::NewSection(bot) => { state.menu = false; state.row_menu = None; state.dialog = Some(SectionDialog { renaming: None, name: String::new(), bot }); }
        Action::RenameSection(id) => {
            state.section_menu = None;
            let name = state.sections.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
            state.dialog = Some(SectionDialog { renaming: Some(id), name, bot: None });
        }
        Action::SectionName(v) => if let Some(d) = &mut state.dialog { d.name = v.chars().take(40).collect() },
        Action::SaveSection => {
            let Some(dialog) = state.dialog.take() else { return Task::none() };
            let name = dialog.name.trim().to_owned();
            if name.is_empty() { state.dialog = Some(dialog); return Task::none(); }
            match dialog.renaming {
                Some(id) => if let Some(section) = state.sections.iter_mut().find(|s| s.id == id) { section.name = name; },
                None => {
                    let id = format!("sec-{}", chrono::Utc::now().timestamp_millis());
                    if let Some(bot) = dialog.bot { state.assigned.insert(bot, id.clone()); }
                    state.sections.push(Section { id, name });
                }
            }
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::DeleteSection(id) => {
            state.section_menu = None;
            state.sections.retain(|s| s.id != id); state.assigned.retain(|_, s| *s != id);
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::MoveSection(id, step) => {
            state.section_menu = None;
            if let Some(i) = state.sections.iter().position(|s| s.id == id) {
                let j = (i as i32 + step).clamp(0, state.sections.len() as i32 - 1) as usize;
                state.sections.swap(i, j);
                if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
            }
        }
        Action::RowMenu(name) => { state.section_menu = None; state.row_menu = if state.row_menu.as_deref() == Some(name.as_str()) { None } else { Some(name) }; }
        Action::SectionMenu(id) => { state.row_menu = None; state.section_menu = if state.section_menu.as_deref() == Some(id.as_str()) { None } else { Some(id) }; }
        Action::MoveTo(bot, section) => {
            state.row_menu = None;
            match section { Some(id) => { state.assigned.insert(bot, id); } None => { state.assigned.remove(&bot); } }
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::NewGroup => { state.menu = false; state.form = None; state.deleting = None; state.error = None; state.group_form = Some((String::new(), Default::default())); app.screen = Screen::Bots; }
        Action::GroupName(v) => if let Some(f) = &mut state.group_form { f.0 = v.chars().take(60).collect() },
        Action::GroupMember(name, on) => if let Some(f) = &mut state.group_form { if on { f.1.insert(name); } else { f.1.remove(&name); } },
        Action::SaveGroup => {
            let (Some(library), Some((name, members))) = (library.clone(), state.group_form.clone()) else { return Task::none() };
            match library.create_group(&name, &members.into_iter().collect::<Vec<_>>()) {
                Ok(group) => { state.group_form = None; state.refresh(Some(&library)); return update(app, Action::OpenGroup(group.id, None)); }
                Err(e) => state.error = Some(format!("{e:#}")),
            }
        }
        Action::OpenGroup(id, _) => {
            let Some(library) = library else { return Task::none() };
            if app.running { state.error = Some(tr("Stop the current response before switching chats.").into()); return Task::none(); }
            match library.group_chat(&id) {
                Ok(summary) => { state.error = None; app.banner = None; app.open_chat(summary); app.screen = Screen::Chat; return iced::widget::operation::focus(super::COMPOSER_ID); }
                Err(e) => state.error = Some(crate::tr_format!("Could not open this group chat: {e:#}", "无法打开该群聊。{e:#}", "無法開啟該群組聊天。{e:#}")),
            }
        }
        Action::DeleteGroup(id, _) => { state.deleting = Some(format!("group:{id}")); state.form = None; app.screen = Screen::Bots; }
        Action::New => {
            app.screen = Screen::Bots; state.menu = false; state.deleting = None; state.error = None;
            state.form = Some(Form { editing: None, name: String::new(), description: String::new(), emoji: "🤖".into(), soul: text_editor::Content::new() });
        }
        Action::Edit(name) => {
            app.screen = Screen::Bots; state.error = None;
            let Some(library) = library else { return Task::none() };
            match library.bot_edit_snapshot(&name) {
                Ok((original, soul)) => state.form = Some(Form {
                    name: original.bot.display_name.clone(), description: original.bot.description.clone(), emoji: original.bot.emoji.clone(),
                    soul: text_editor::Content::with_text(&soul), editing: Some((original, soul)),
                }),
                Err(error) => { state.form = None; state.error = Some(format!("{error:#}")); }
            }
        }
        Action::Cancel => {
            if state.dialog.take().is_some() { return Task::none(); }
            state.group_form = None;
            state.form = None; state.deleting = None; state.error = None; state.menu = false; app.screen = Screen::Chat;
        }
        Action::Name(v) => if let Some(f) = &mut state.form { f.name = v },
        Action::Description(v) => if let Some(f) = &mut state.form { f.description = v },
        Action::Emoji(v) => if let Some(f) = &mut state.form { f.emoji = v.chars().take(4).collect() },
        Action::Soul(a) => if let Some(f) = &mut state.form { f.soul.perform(a) },
        Action::Save | Action::SaveAndRefresh => {
            let (Some(library), Some(form)) = (library, &state.form) else { return Task::none() };
            match form.save(&library) {
                Ok(bot) => { let created = form.editing.is_none(); state.form = None; state.error = None; state.refresh(Some(&library));
                    if created { return update(app, Action::Open(bot.name)); } app.screen = Screen::Chat;
                    app.note(tr(super::profiles::INSTRUCTION_SAVE_NOTICE));
                    if let Some(profile) = refresh_profile { return super::profiles::refresh_instructions(app, profile); }
                }
                Err(e) => state.error = Some(tr(&format!("{e:#}")).into()),
            }
        }
        Action::Delete(name) => { state.deleting = Some(name); state.form = None; app.screen = Screen::Bots; }
        Action::ConfirmDelete => {
            let (Some(library), Some(name)) = (library, state.deleting.take()) else { return Task::none() };
            let open = app.current.as_ref().is_some_and(|c| c.bot.as_deref() == Some(name.as_str())
                || name.strip_prefix("group:").is_some_and(|group| c.bot.as_deref() == Some(&format!("group:{group}"))));
            if open && app.running { state.error = Some(tr("Stop the current response before deleting this bot.").into()); return Task::none(); }
            if let Some(id) = name.strip_prefix("group:") {
                match library.delete_group(id) {
                    Ok(()) => {
                        state.refresh(Some(&library));
                        if open { app.screen = Screen::Bots; let _ = app.update(Message::NewChat); app.screen = Screen::Bots; }
                    }
                    Err(e) => state.error = Some(format!("{e:#}")),
                }
            } else {
                let root = library.root().to_owned();
                let provider = app.config.clone();
                let request_name = name.clone();
                let result_root = root.clone();
                return Task::perform(
                    super::local_gateway::catalog_request(root, provider, "catalog.bot.delete", serde_json::json!({"name":request_name})),
                    move |result| Message::Bot(Action::DeleteDone(name, result_root, result)),
                );
            }
        }
        Action::DeleteDone(name, root, result) => {
            let Some(library) = library else { return Task::none() };
            if library.root() != root { return Task::none(); }
            match result {
                Ok(outcome) => {
                    state.error = None;
                    state.refresh(Some(&library));
                    if app.current.as_ref().is_some_and(|current| current.bot.as_deref() == Some(name.as_str())) {
                        app.create_chat();
                        app.screen = Screen::Bots;
                    }
                    if outcome["retained_profile"].is_string() {
                        app.note(crate::tr_format!("Bot removed. Its files are available under {name} in Profiles.", "已移除机器人。文件保留在个人资料中的 {name} 下。", "已移除機器人。檔案保留在設定檔中的 {name} 下。"));
                    }
                }
                Err(error) => {
                    state.deleting = Some(name);
                    state.error = Some(crate::tr_format!("Could not delete bot: {error}", "无法删除机器人。{error}", "無法刪除機器人。{error}"));
                }
            }
        }
        Action::EditGroup(..) | Action::RemoteRefresh | Action::RemoteLoaded(..) | Action::RemoteGroupsLoaded(..) | Action::RemoteOpened(..) | Action::RemoteSaved(..) => {}
    }
    Task::none()
}

fn remote_current(app:&Mercury,key:&str,epoch:u64)->bool {
    app.chat.connected() && remote_view_matches(key,epoch,app.chat.route_key().as_deref(),app.run_id,&app.bots.remote_key)
}
fn remote_view_matches(key:&str,epoch:u64,current_key:Option<&str>,current_epoch:u64,roster_key:&str)->bool {
    current_epoch==epoch && current_key==Some(key) && roster_key==key
}

/// The most groups one host page returns; the gateway refuses more.
const HOST_PAGE: usize = 200;
/// A bound on paging, so a gateway that never clears `next_offset` cannot spin.
const HOST_PAGES: usize = 20;

/// Whether `groups.list_all` was refused rather than failing. An older gateway
/// has no such method and a profile-bound client is answered `permission_denied`;
/// both keep their own `groups.list`.
fn host_listing_unavailable(reason: Option<&str>) -> bool {
    matches!(reason, Some("method_not_found" | "unsupported_method" | "unsupported_control" | "permission_denied"))
}

/// Offsets index the combined inventory. If a store drops out mid-read, even
/// the other profiles' rows can shift and the result cannot confirm removals.
fn next_page(page: &mut HostPage, offset: usize, unread: &[String]) -> Result<Option<usize>, String> {
    page.unread_profiles.sort_unstable();
    page.unread_profiles.dedup();
    if page.groups.len() > HOST_PAGE
        || (offset != 0 && (page.groups.is_empty() || page.unread_profiles != unread))
        || page.groups.iter().any(|row| page.unread_profiles.contains(&row.profile_key()))
        || page.next_offset.is_some_and(|next| next <= offset || next != offset + page.groups.len())
    {
        return Err(tr("The gateway returned an incomplete group list. Refresh to try again.").into());
    }
    Ok(page.next_offset)
}

/// Read the host-wide group inventory, one page at a time, or fall back to the
/// caller's own profile when the gateway does not offer it.
async fn list_groups(conn: std::sync::Arc<super::remote::Connection>) -> Result<GroupListing, String> {
    let mut offset = 0;
    let mut rows = Vec::new();
    let mut unread = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..HOST_PAGES {
        match conn.request_reason("groups.list_all", json!({"limit":HOST_PAGE,"offset":offset})).await {
            Ok(value) => {
                let mut page = serde_json::from_value::<HostPage>(value).map_err(|_| tr("The gateway returned an invalid group list.").to_owned())?;
                let next = next_page(&mut page, offset, &unread)?;
                // A rename can move a previously listed room onto this page and skip another.
                if page.groups.iter().any(|row| !seen.insert(row.identity())) {
                    return Err(tr("The gateway group list changed. Refresh to try again.").into());
                }
                rows.extend(page.groups);
                unread = page.unread_profiles;
                let Some(next) = next else { return Ok(GroupListing::Host { rows, unread }); };
                offset = next;
            }
            Err((_, reason)) if host_listing_unavailable(reason.as_deref()) => {
                let value = conn.request("groups.list", json!({})).await?;
                let rows = serde_json::from_value::<Vec<RemoteGroup>>(value["groups"].clone())
                    .map_err(|_| tr("The gateway returned an invalid group list.").to_owned())?;
                return Ok(GroupListing::Scoped(rows));
            }
            Err((error, _)) => return Err(error),
        }
    }
    Err(tr("The gateway group list exceeded the page limit. The previous list was kept.").into())
}

/// Fold a host listing into the per-profile cache. A profile named in `unread`
/// keeps the rows last seen for it; every other profile is replaced by what the
/// listing returned, so a group it no longer carries is removed.
fn merge_host_groups(cache: &mut std::collections::BTreeMap<String, Vec<RemoteGroup>>, rows: Vec<RemoteGroup>, unread: &[String]) -> Vec<RemoteGroup> {
    let mut fresh: std::collections::BTreeMap<String, Vec<RemoteGroup>> = Default::default();
    for row in rows { fresh.entry(row.profile_key()).or_default().push(row); }
    let listed: std::collections::BTreeSet<String> = fresh.keys().cloned().collect();
    for (profile, rows) in fresh { cache.insert(profile, rows); }
    cache.retain(|profile, _| listed.contains(profile) || unread.iter().any(|name| name == profile));
    let mut seen = std::collections::HashSet::new();
    let mut rows: Vec<RemoteGroup> = cache.values().flatten().filter(|row| seen.insert(row.identity())).cloned().collect();
    rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.profile.clone(), row.id.clone()));
    rows
}

/// A `groups.list` row arrives without a profile: it belongs to the connection that listed it.
/// Binding it where the listing arrives is what lets display, open, confirmation and the write
/// agree on one owner instead of falling back to `default`.
fn scoped_group(mut group: RemoteGroup, owner: Option<&str>) -> RemoteGroup {
    group.profile = owner.map(str::to_owned);
    group
}

/// Whether a roster reply belongs to this window's connection, generation and request.
fn roster_reply_current(app:&Mercury,key:&str,epoch:u64,revision:u64)->bool {
    app.chat.route_key().as_deref()==Some(key) && app.run_id==epoch && app.bots.remote_key==key && app.bots.remote_revision==revision
}

/// The row's label: a group from another profile names it, so repeated names stay apart.
fn group_label(group: &RemoteGroup, active_profile: Option<&str>) -> String {
    match group.profile.as_deref().filter(|profile| *profile != active_profile.unwrap_or("default")) {
        Some(profile) => format!("{} \u{00b7} {}", group.name, profile),
        None => group.name.clone(),
    }
}

/// What the roster says about profiles whose last listing could not be read.
fn unread_note(unread:&[String])->Option<String> {
    (!unread.is_empty()).then(|| crate::tr_format!("Showing the last known groups for: {}", "显示以下配置文件的最近已知群聊：{}", "顯示以下設定檔的最近已知群組：{}", unread.join(", ")))
}

/// Whether the row's owner is the profile this window serves. A row whose owner is not
/// established is withheld on a named route, never sent to `default` on its behalf.
fn same_profile(group: &RemoteGroup, active_profile: Option<&str>) -> bool {
    owns_profile(group.profile.as_deref(), active_profile)
}

/// Whether a row's profile is the one this window serves.
fn owns_profile(profile: Option<&str>, active_profile: Option<&str>) -> bool {
    profile.unwrap_or("default") == active_profile.unwrap_or("default")
}

/// The profile this window's connection serves, when it names one.
fn active_profile(app: &Mercury) -> Option<String> {
    app.chat.connection().and_then(|connection| connection.route.profile().map(str::to_owned))
}

/// Whether the roster audience is this row, not a same-id row on another profile.
fn selected_group(group: &RemoteGroup, audience: &Option<mercury_library::RosterAudience>, active: Option<&str>) -> bool {
    same_profile(group, active) && matches!(audience, Some(mercury_library::RosterAudience::Group{group_id}) if group_id == &group.id)
}
#[cfg(test)]
mod remote_tests {
    use super::*;
    #[test]
    fn roster_responses_are_bound_to_gateway_generation_and_entry() {
        assert!(remote_view_matches("gateway-a",7,Some("gateway-a"),7,"gateway-a"));
        assert!(!remote_view_matches("gateway-a",7,Some("gateway-b"),7,"gateway-a"));
        assert!(!remote_view_matches("gateway-a",7,Some("gateway-a"),8,"gateway-a"));
        let root=tempfile::tempdir().unwrap();
        let response=json!({"session_id":"s1","bot":{"id":"b1","name":"ada","display_name":"Ada"}});
        let summary=roster_summary(root.path(),"gateway-a",true,"b1",&response).unwrap();
        assert_eq!(summary.roster_audience,Some(mercury_library::RosterAudience::Bot{registration_id:"b1".into(),profile_name:"ada".into()}));
        assert!(roster_summary(root.path(),"gateway-a",true,"b2",&response).is_err());
        assert_ne!(summary.directory,roster_summary(root.path(),"gateway-b",true,"b1",&response).unwrap().directory);
    }
}
fn roster_summary(root:&std::path::Path,key:&str,bot:bool,id:&str,value:&Value)->Result<mercury_library::SessionSummary,String> {
    let session=value["session_id"].as_str().filter(|s|!s.is_empty()&&s.len()<=256).ok_or(tr("The gateway returned no chat."))?;
    let entry=if bot {&value["bot"]} else {&value["group"]};
    if entry["id"].as_str()!=Some(id) {return Err(tr("The gateway returned a different roster entry.").into());}
    let audience=if bot {
        let name=entry["name"].as_str().filter(|s|!s.is_empty()).ok_or(tr("The gateway returned an invalid bot."))?;
        mercury_library::RosterAudience::Bot {registration_id:id.into(),profile_name:name.into()}
    } else {mercury_library::RosterAudience::Group {group_id:id.into()}};
    let title=entry["display_name"].as_str().or_else(||entry["name"].as_str()).unwrap_or("Chat");
    super::remote::remote_summary(root,key,&json!({"id":session,"title":title,"project_id":null,"roster_audience":audience})).ok_or_else(||tr("The gateway returned an invalid chat.").into())
}
fn remote_refresh(app:&mut Mercury)->Task<Message> {
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else { app.bots.error=Some(tr("Select a signed-in gateway first.").into()); return Task::none() };
    if app.bots.remote_key!=key { app.bots.clear_remote(); app.bots.remote_key=key.clone(); }
    app.bots.error=None;
    app.bots.remote_revision=app.bots.remote_revision.wrapping_add(1);
    let revision=app.bots.remote_revision; let epoch=app.run_id;
    let bots=conn.clone(); let bot_key=key.clone(); let groups=conn; let group_key=key;
    Task::batch([
        Task::perform(async move {bots.request("bots.list",json!({})).await},move |result|Message::Bot(Action::RemoteLoaded(bot_key.clone(),epoch,revision,true,result))),
        Task::perform(async move {list_groups(groups).await},move |result|Message::Bot(Action::RemoteGroupsLoaded(group_key.clone(),epoch,revision,result))),
    ])
}
/// Why a group row was not opened: this window addresses one profile, and a row opens only on the
/// profile it names. A row listed without an owner is not `default`'s on a named route, so it is
/// refused rather than sent to a profile the row does not carry.
fn open_refusal(profile:Option<&str>,active:Option<&str>)->String {
    let served=active.unwrap_or("default");
    match profile {
        Some(profile)=>crate::tr_format!("This window serves {}. Open {}'s window to reach its group.", "此窗口服务{}。请打开{}的窗口以访问其群聊。", "此視窗服務{}。請開啟{}的視窗以存取其群組。", served, profile),
        None=>crate::tr_format!("This window serves {}. That group is listed without a profile, so it opens only from its own profile's window.", "此窗口服务{}。该群聊未标明配置文件，只能从其配置文件的窗口打开。", "此視窗服務{}。該群組未標明設定檔，只能從其設定檔的視窗開啟。", served),
    }
}
/// Resolve the connection and optional target profile for opening a roster row.
/// Same-profile rows and bots open on the active connection. A row from another profile on a
/// shared stock host opens on that profile's route when the host advertises it, without touching
/// the active connection until the open succeeds.
fn open_target(
    app: &Mercury,
    conn: &std::sync::Arc<super::remote::Connection>,
    bot: bool,
    profile: Option<&str>,
) -> Result<(std::sync::Arc<super::remote::Connection>, Option<String>, bool), String> {
    if bot || owns_profile(profile, conn.route.profile()) {
        return Ok((conn.clone(), None, false));
    }
    if let Some(target) = profile
        && conn.route.is_stock()
        && app.connections.stock_profiles.iter().any(|candidate| candidate.name == target)
        && let Some(root) = app.library.as_ref().map(|library| library.root().to_owned())
    {
        let route = conn.route.clone().for_stock_profile(target)?;
        if let Some(live) = app.gateway_pool.get(&route).filter(|live| live.matches(&root, &route)) {
            return Ok((live.clone(), Some(target.to_owned()), false));
        }
        return Ok((super::remote::Connection::new(root, route, app.config.clone()), Some(target.to_owned()), true));
    }
    Err(open_refusal(profile, conn.route.profile()))
}
fn remote_open(app:&mut Mercury,id:String,bot:bool,profile:Option<String>)->Task<Message> {
    if app.running || app.bots.remote_busy { app.bots.error=Some(tr("Wait for the current work before switching chats.").into()); return Task::none(); }
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else { return Task::none() };
    if app.bots.remote_key!=key { return Task::none(); }
    let (target_conn,target_profile,close_after)=match open_target(app,&conn,bot,profile.as_deref()) {
        Ok(resolved)=>resolved,
        Err(error)=>{app.bots.error=Some(error);return Task::none();}
    };
    let target_key=target_conn.route.view_key().unwrap_or_default();
    app.bots.remote_open=app.bots.remote_open.wrapping_add(1); let serial=app.bots.remote_open; let epoch=app.run_id;
    let params=if bot {json!({"bot_id":id})} else {json!({"group_id":id})};
    Task::perform(
        async move {
            let result=target_conn.request(if bot {"bots.open"} else {"groups.open"},params).await;
            if close_after { target_conn.close(); }
            result
        },
        move |result|Message::Bot(Action::RemoteOpened(key.clone(),target_key.clone(),target_profile.clone(),epoch,serial,bot,id.clone(),result)),
    )
}
fn remote_opened(
    app: &mut Mercury,
    target_key: &str,
    target_profile: Option<String>,
    bot: bool,
    id: &str,
    result: Result<Value, String>,
) -> Task<Message> {
    match result {
        Ok(value) => {
            let Some(root) = app.library.as_ref().map(|library| library.root().to_owned()) else {
                return Task::none();
            };
            match roster_summary(&root, target_key, bot, id, &value) {
                Ok(summary) => {
                    app.bots.error = None;
                    if let Some(profile) = target_profile {
                        app.open_remote_roster_on_profile(&profile, summary);
                        return Task::none();
                    }
                    app.open_remote_roster(summary);
                    remote_refresh(app)
                }
                Err(error) => { app.bots.error = Some(error); Task::none() }
            }
        }
        Err(error) => { app.bots.error = Some(error); Task::none() }
    }
}
fn remote_write(app:&mut Mercury,method:&'static str,params:Value,deleted:bool,id:String)->Task<Message> {
    if app.bots.remote_busy || app.running { return Task::none(); }
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else {return Task::none()};
    if app.bots.remote_key!=key { return Task::none(); }
    app.bots.remote_busy=true; app.bots.remote_write=app.bots.remote_write.wrapping_add(1);
    let serial=app.bots.remote_write; let epoch=app.run_id;
    Task::perform(async move {conn.request(method,params).await},move |result|Message::Bot(Action::RemoteSaved(key.clone(),epoch,serial,deleted,id.clone(),result)))
}
/// Open the edit form for the row this window owns. A row from another profile, or one whose
/// owner is not established on this route, is refused by name instead of being written on `default`.
fn remote_edit(app:&mut Mercury,id:String,profile:Option<String>) {
    let active=active_profile(app);
    if !owns_profile(profile.as_deref(),active.as_deref()) {
        app.bots.error=Some(crate::tr_format!("That group belongs to {}. Open that profile's window to edit it.", "该群聊属于{}。请打开该配置文件的窗口进行编辑。", "該群組屬於{}。請開啟該設定檔的視窗進行編輯。", profile.as_deref().unwrap_or("default")));
    } else if let Some(group)=app.bots.remote_groups.iter().find(|group|group.id==id && group.profile==profile) {
        app.bots.remote_open=app.bots.remote_open.wrapping_add(1);
        app.bots.group_form=Some((group.name.clone(),group.members.iter().map(|member|member.id.clone()).collect())); app.bots.remote_editing=Some(GroupKey{id,profile}); app.bots.error=None; app.screen=Screen::Bots;
    }
}

/// Write the group form on the profile the edit came from, and refuse a form whose target is no
/// longer a row this window owns.
fn remote_save(app:&mut Mercury)->Task<Message> {
    let Some((name,members))=&app.bots.group_form else { return Task::none() };
    let editing=app.bots.remote_editing.clone();
    if let Some(key)=&editing && !key.owns(active_profile(app).as_deref()) {
        app.bots.error=Some(crate::tr_format!("That group belongs to another profile. Switch to it before saving.", "该群聊属于其他配置文件。保存前请切换到该配置文件。", "該群組屬於其他設定檔。儲存前請切換到該設定檔。"));
        return Task::none();
    }
    let params=if let Some(key)=&editing {json!({"group_id":key.id,"name":name,"members":members})} else {json!({"name":name,"members":members})};
    remote_write(app,if editing.is_some(){"groups.update"}else{"groups.create"},params,false,String::new())
}

/// Open the delete confirmation for a row this window owns, and name another profile's row instead.
fn remote_delete(app:&mut Mercury,id:String,profile:Option<String>) {
    let active=active_profile(app);
    if !owns_profile(profile.as_deref(),active.as_deref()) {
        app.bots.error=Some(crate::tr_format!("That group belongs to {}. Open that profile's window to delete it.", "该群聊属于{}。请打开该配置文件的窗口进行删除。", "該群組屬於{}。請開啟該設定檔的視窗進行刪除。", profile.as_deref().unwrap_or("default")));
    } else {app.bots.remote_open=app.bots.remote_open.wrapping_add(1);app.bots.remote_deleting=Some(GroupKey{id,profile});app.bots.error=None;app.screen=Screen::Bots;}
}

/// Delete the row its confirmation names, after checking it still belongs to this window's profile.
fn remote_confirm_delete(app:&mut Mercury)->Task<Message> {
    let Some(key)=app.bots.remote_deleting.clone() else { return Task::none() };
    if !key.owns(active_profile(app).as_deref()) {app.bots.error=Some(crate::tr_format!("That group belongs to another profile. Switch to it before deleting.", "该群聊属于其他配置文件。删除前请切换到该配置文件。", "該群組屬於其他設定檔。刪除前請切換到該設定檔。"));return Task::none();}
    remote_write(app,"groups.delete",json!({"group_id":key.id}),true,key.id)
}
/// Apply a landed roster write: close the form, announce a scope the Teams administrator must
/// register when the write created the group, close a roster the delete removed, and refresh.
fn remote_saved(app:&mut Mercury,deleted:bool,id:String,value:&Value)->Task<Message> {
    let created=!deleted && app.bots.remote_editing.is_none();
    app.bots.group_form=None;app.bots.remote_editing=None;app.bots.remote_deleting=None;app.bots.error=None;app.screen=Screen::Chat;
    if created && value["group"]["scope_id"].is_string() {app.note(tr("Group created. An administrator must register its scope and grant access in Teams."));}
    if deleted && matches!(&app.chat.roster_audience,Some(mercury_library::RosterAudience::Group{group_id}) if *group_id==id) {app.close_deleted_roster();}
    remote_refresh(app)
}
pub(super) fn update_remote(app:&mut Mercury,action:Action)->Task<Message> {
    match action {
        Action::Roster(on)=>{
            if !on && app.chat.roster_audience.is_some() && app.running {app.note(tr("Wait for the current turn before changing scope."));return Task::none();}
            app.bots.roster=on; app.bots.menu=false;
            if on { return remote_refresh(app); }
            app.bots.remote_open=app.bots.remote_open.wrapping_add(1);
            app.bots.remote_write=app.bots.remote_write.wrapping_add(1); app.bots.remote_busy=false;
            app.bots.group_form=None; app.bots.remote_editing=None; app.bots.remote_deleting=None;
            if app.screen==Screen::Bots {app.screen=Screen::Chat;}
            if app.chat.roster_audience.is_some() { return app.select_gateway_scope(None); }
        }
        Action::RemoteRefresh=>return remote_refresh(app),
        Action::RemoteLoaded(key,epoch,revision,true,result) if roster_reply_current(app,&key,epoch,revision)=>match result {
            Ok(value)=>match serde_json::from_value::<Vec<RemoteBot>>(value["bots"].clone()) {Ok(rows)=>app.bots.remote_bots=rows,Err(_)=>app.bots.error=Some(tr("The gateway returned an invalid bot list.").into())},
            Err(error)=>{app.bots.remote_bots.clear();app.bots.error=Some(error);}
        },
        Action::RemoteGroupsLoaded(key,epoch,revision,result) if roster_reply_current(app,&key,epoch,revision)=>match result {
            Ok(GroupListing::Host{rows,unread})=>{app.bots.remote_groups=merge_host_groups(&mut app.bots.remote_group_cache,rows,&unread);app.bots.remote_unread=unread;},
            Ok(GroupListing::Scoped(rows))=>{let owner=active_profile(app);app.bots.remote_group_cache.clear();app.bots.remote_unread.clear();app.bots.remote_groups=rows.into_iter().map(|group|scoped_group(group,owner.as_deref())).collect();},
            Err(error)=>app.bots.error=Some(error),
        },
        Action::Open(id)=>return remote_open(app,id,true,None),
        Action::OpenGroup(id,profile)=>return remote_open(app,id,false,profile),
        Action::RemoteOpened(key,target_key,target_profile,epoch,serial,bot,id,result) if remote_current(app,&key,epoch) && app.bots.remote_open==serial=>{
            return remote_opened(app,&target_key,target_profile,bot,&id,result);
        }
        Action::NewGroup=>{app.bots.remote_open=app.bots.remote_open.wrapping_add(1);app.bots.group_form=Some((String::new(),Default::default())); app.bots.remote_editing=None; app.bots.remote_deleting=None; app.bots.error=None; app.screen=Screen::Bots;}
        Action::EditGroup(id,profile)=>remote_edit(app,id,profile),
        Action::GroupName(value)=>if let Some(form)=&mut app.bots.group_form {form.0=value.chars().take(120).collect()},
        Action::GroupMember(id,on)=>if let Some(form)=&mut app.bots.group_form {if on {form.1.insert(id);} else {form.1.remove(&id);}},
        Action::SaveGroup=>return remote_save(app),
        Action::DeleteGroup(id,profile)=>remote_delete(app,id,profile),
        Action::ConfirmDelete=>return remote_confirm_delete(app),
        Action::RemoteSaved(key,epoch,serial,deleted,id,result) if remote_current(app,&key,epoch) && app.bots.remote_write==serial=>{
            app.bots.remote_busy=false;
            match result {
                Ok(value)=>return remote_saved(app,deleted,id,&value),
                Err(error)=>app.bots.error=Some(error),
            }
        }
        Action::RemoteSaved(key,_,serial,_,_,_) if app.chat.route_key().as_deref()==Some(key.as_str()) && app.bots.remote_write==serial=>{app.bots.remote_busy=false;return remote_refresh(app);}
        Action::Cancel=>{app.bots.remote_write=app.bots.remote_write.wrapping_add(1);app.bots.remote_busy=false;app.bots.group_form=None;app.bots.remote_editing=None;app.bots.remote_deleting=None;app.bots.error=None;app.screen=Screen::Chat;}
        _=>{}
    }
    Task::none()
}

fn remote_sidebar(app:&Mercury)->Element<'_,Message> {
    let state=&app.bots; let p=ui::palette(app.dark);
    let mut content=column![row![text(tr("GATEWAY BOTS")).size(11).font(ui::medium()).color(p.muted),Space::new().width(Fill),
        button(text(tr("Refresh")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::RemoteRefresh)),
        button(text(tr("New group")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::NewGroup))].align_y(Alignment::Center)].spacing(6);
    if let Some(error)=&state.error {content=content.push(text(error).size(12).color(Color::from_rgb8(220,80,80)));}
    for bot in &state.remote_bots {
        let label=if bot.emoji.is_empty() {bot.display_name.clone()} else {format!("{} {}",bot.emoji,bot.display_name)};
        let selected=matches!(&app.chat.roster_audience,Some(mercury_library::RosterAudience::Bot{registration_id,..}) if registration_id==&bot.id);
        content=content.push(button(text(label).size(13)).padding([6,8]).width(Fill).style(move |theme,status|{let mut style=ui::quiet_button(theme,status);if selected {style.background=Some(Color{a:0.08,..p.accent}.into());}style}).on_press(Message::Bot(Action::Open(bot.id.clone()))));
    }
    if !state.remote_groups.is_empty(){content=content.push(text(tr("GROUP CHATS")).size(11).font(ui::medium()).color(p.muted));}
    if let Some(note)=unread_note(&state.remote_unread) {content=content.push(text(note).size(11).color(p.muted));}
    let active_profile=app.chat.connection().and_then(|connection|connection.route.profile().map(str::to_owned));
    for group in &state.remote_groups {
        let selected=selected_group(group,&app.chat.roster_audience,active_profile.as_deref());
        let mut actions=row![button(text(group_label(group,active_profile.as_deref())).size(13)).padding([6,8]).width(Fill).style(move |theme,status|{let mut style=ui::quiet_button(theme,status);if selected {style.background=Some(Color{a:0.08,..p.accent}.into());}style}).on_press(Message::Bot(Action::OpenGroup(group.id.clone(),group.profile.clone())))];
        if same_profile(group,active_profile.as_deref()) {actions=actions.push(button(text(tr("Edit")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::EditGroup(group.id.clone(),group.profile.clone()))))
            .push(button(text(tr("Delete")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::DeleteGroup(group.id.clone(),group.profile.clone()))));}
        content=content.push(actions.align_y(Alignment::Center));
    }
    if state.remote_bots.is_empty() && state.remote_groups.is_empty() && state.error.is_none() {content=content.push(text(tr("No accessible bots or groups.")).size(12).color(p.muted));}
    scrollable(container(content).padding([8,10])).height(Fill).into()
}

fn remote_view(app:&Mercury)->Element<'_,Message> {
    let state=&app.bots; let p=ui::palette(app.dark);
    let mut body=column![].spacing(14).max_width(720);
    if let Some(error)=&state.error {body=body.push(text(error).size(12).color(Color::from_rgb8(220,80,80)));}
    if let Some((name,members))=&state.group_form {
        body=body.push(text(if state.remote_editing.is_some(){tr("Edit group")}else{tr("New group")}).size(20).font(ui::medium()))
            .push(text_input(tr("Group name"),name).size(13).padding(8).on_input(|v|Message::Bot(Action::GroupName(v))))
            .push(text(tr("Bot members")).size(12).font(ui::medium()));
        for bot in &state.remote_bots {let id=bot.id.clone();body=body.push(iced::widget::checkbox(members.contains(&id)).label(bot.display_name.clone()).on_toggle(move |on|Message::Bot(Action::GroupMember(id.clone(),on))).text_size(13));}
        body=body.push(row![button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
            button(text(if state.remote_busy {tr("Saving…")}else{tr("Save group")}).size(12)).padding([6,12]).on_press_maybe((!state.remote_busy&&!name.trim().is_empty()&&(2..=32).contains(&members.len())).then_some(Message::Bot(Action::SaveGroup)))].spacing(8));
    } else if let Some(key)=&state.remote_deleting {
        let name=state.remote_groups.iter().find(|group|group.id==key.id && group.profile==key.profile).map(|group|group.name.as_str()).unwrap_or(tr("group"));
        body=body.push(text(crate::tr_format!("Delete {name}?", "确定删除{name}吗？", "確定刪除{name}嗎？")).size(20).font(ui::medium()))
            .push(row![button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(tr("Delete group")).size(12)).padding([6,12]).on_press_maybe((!state.remote_busy).then_some(Message::Bot(Action::ConfirmDelete)))].spacing(8));
    } else {body=body.push(text(tr("Select a gateway bot or group from the roster.")).size(13).color(p.muted));}
    scrollable(container(body).padding([28,40]).center_x(Fill)).height(Fill).into()
}

fn avatar(bot: &Bot, size: u16, p: ui::Palette) -> Element<'static, Message> {
    let glyph_size = f32::from(size) * 0.55;
    let glyph: Element<'static, Message> = if bot.emoji.is_empty() {
        let initial = bot.display_name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
        text(initial).size(glyph_size).into()
    } else if bot.emoji.chars().all(char::is_alphanumeric) {
        text(bot.emoji.clone()).size(glyph_size).into()
    } else if let Some(face) = super::appearance::emoji_font(&bot.emoji) {
        iced::widget::text(bot.emoji.clone())
            .font(face)
            .shaping(iced::widget::text::Shaping::Advanced)
            .size(glyph_size)
            .into()
    } else {
        ui::icon("robot", glyph_size.round() as u16, p.foreground).into()
    };
    let size = f32::from(size);
    container(glyph).center_x(size).center_y(size)
        .style(move |_| ui::panel(Color { a: 0.12, ..p.accent }, size / 2.0, None))
        .into()
}

/// The roster that replaces the session list while the BOTS tab is active
/// (roster-pane-toolbar.tsx + roster-pane-content.tsx).
pub(super) fn sidebar(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let state = &app.bots;
    if app.chat.is_remote() || app.connections.config.mode != super::connections::Mode::Local { return remote_sidebar(app); }
    let active = state.active(app).map(|b| b.name.clone());
    let tool = |glyph: &'static str, message: Message| button(ui::icon(glyph, 14, p.muted)).padding(4).style(ui::quiet_button).on_press(message);
    let header = row![
        text(tr("BOTS")).size(11).font(ui::medium()).color(p.ink(0.55)),
        Space::new().width(Fill),
        iced::widget::tooltip(tool(if state.toasts { "bell" } else { "bell-slash" }, Message::Bot(Action::Toasts)),
            text(if state.toasts { tr("Bot activity notifications on") } else { tr("Bot activity notifications off") }).size(11), iced::widget::tooltip::Position::Bottom),
        iced::widget::tooltip(tool("add", Message::Bot(Action::Menu)), text(tr("New bot or group chat")).size(11), iced::widget::tooltip::Position::Bottom),
    ].spacing(2).align_y(Alignment::Center).padding(iced::Padding { top: 10.0, right: 10.0, bottom: 6.0, left: 10.0 });
    let mut col = column![header];
    if let Some(bot) = state.active(app) && let Some(home) = app.library.as_ref().and_then(|l| l.bot_profile(&bot.name).ok()) {
        col = col.push(container(super::bot_screen::hero(app, &bot.name, &home)).padding([4, 10]));
    }
    if state.menu {
        let item = |glyph: &'static str, label: &'static str, message: Option<Message>| button(row![ui::icon(glyph, 13, p.muted), text(label).size(12)].spacing(8).align_y(Alignment::Center))
            .padding([6, 8]).width(Fill).style(ui::quiet_button).on_press_maybe(message);
        col = col.push(container(column![
            item("hubot", tr("New bot"), Some(Message::Bot(Action::New))),
            item("organization", tr("New group chat"), (state.bots.len() >= 2).then_some(Message::Bot(Action::NewGroup))),
            rule::horizontal(1),
            item("new-folder", tr("New section"), Some(Message::Bot(Action::NewSection(None)))),
        ].spacing(1)).padding(4).width(Fill).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
    }
    if state.bots.is_empty() && state.groups.is_empty() {
        col = col.push(container(column![ui::icon("hubot", 22, p.ink(0.4)), text(tr("No bots yet")).size(13).font(ui::medium()),
            text(tr("Create your first bot.")).size(12).color(p.muted)].spacing(6).align_x(Alignment::Center)).center_x(Fill).center_y(Fill).height(Fill));
        return col.into();
    }
    if let Some(dialog) = &state.dialog {
        col = col.push(container(column![
            text(if dialog.renaming.is_some() { tr("Rename section") } else { tr("New section") }).size(12).font(ui::medium()),
            crate::wayland::ime_input(text_input(tr("e.g. Clients"), &dialog.name).size(13).padding([6, 8]).on_input(|v| Message::Bot(Action::SectionName(v))).on_submit(Message::Bot(Action::SaveSection))),
            row![Space::new().width(Fill), button(text(tr("Cancel")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(if dialog.renaming.is_some() { tr("Rename") } else { tr("Create") }).size(12)).padding([4, 10]).on_press_maybe((!dialog.name.trim().is_empty()).then_some(Message::Bot(Action::SaveSection)))].spacing(6),
        ].spacing(8)).padding(8).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
    }
    let section_of = |bot: &Bot| state.assigned.get(&bot.name).filter(|id| state.sections.iter().any(|s| &s.id == *id)).cloned();
    let mut groups: Vec<(Option<&Section>, Vec<&Bot>)> = state.sections.iter().map(|s| (Some(s), state.bots.iter().filter(|b| section_of(b).as_deref() == Some(s.id.as_str())).collect())).collect();
    groups.push((None, state.bots.iter().filter(|b| section_of(b).is_none()).collect()));
    let mut list = column![].spacing(1);
    for (section, bots) in groups {
        if !state.sections.is_empty() {
            let label = section.map_or(tr("Unassigned").to_owned(), |s| s.name.clone());
            let mut head = row![text(label.to_uppercase()).size(11).font(ui::medium()).color(p.ink(0.55)), Space::new().width(Fill)].align_y(Alignment::Center);
            if let Some(section) = section { head = head.push(button(ui::icon("ellipsis", 12, p.muted)).padding(2).style(ui::quiet_button).on_press(Message::Bot(Action::SectionMenu(section.id.clone())))); }
            list = list.push(container(head).padding(iced::Padding { top: 10.0, right: 4.0, bottom: 4.0, left: 8.0 }));
            if let Some(section) = section && state.section_menu.as_deref() == Some(section.id.as_str()) {
                let id = section.id.clone();
                let item = |label: &'static str, message: Message| button(text(label).size(12)).padding([5, 8]).width(Fill).style(ui::quiet_button).on_press(message);
                list = list.push(container(column![item(tr("Rename…"), Message::Bot(Action::RenameSection(id.clone()))), item(tr("Move up"), Message::Bot(Action::MoveSection(id.clone(), -1))),
                    item(tr("Move down"), Message::Bot(Action::MoveSection(id.clone(), 1))), item(tr("Delete section"), Message::Bot(Action::DeleteSection(id)))].spacing(1))
                    .padding(4).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
            }
            if section.is_some() && bots.is_empty() { list = list.push(container(text(tr("Right-click a bot to move it here")).size(11).color(p.muted)).padding([2, 8])); }
        }
        for bot in bots {
        let selected = active.as_deref() == Some(bot.name.as_str()) && app.screen == Screen::Chat;
        let subtitle = if bot.description.is_empty() { format!("@{}", bot.name) } else { bot.description.clone() };
        let row_content = row![avatar(bot, 24, p), column![text(bot.display_name.clone()).size(13), text(clip(&subtitle, 30)).size(11).color(p.muted)].spacing(1)]
            .spacing(9).align_y(Alignment::Center);
        let bot_row = button(row_content).padding([5, 8]).width(Fill).on_press(Message::Bot(Action::Open(bot.name.clone())))
            .style(move |t, s| { let mut style = ui::quiet_button(t, s); if selected { style.background = Some(Color { a: 0.08, ..p.accent }.into()); } style });
        list = list.push(iced::widget::mouse_area(bot_row).on_right_press(Message::Bot(Action::RowMenu(bot.name.clone()))));
        if state.row_menu.as_deref() == Some(bot.name.as_str()) {
            let name = bot.name.clone();
            let item = |label: String, message: Message| button(text(label).size(12)).padding([5, 8]).width(Fill).style(ui::quiet_button).on_press(message);
            let mut menu = column![item(tr("Edit…").into(), Message::Bot(Action::Edit(name.clone())))].spacing(1);
            menu = menu.push(container(text(tr("Move to section")).size(11).color(p.muted)).padding([4, 8]));
            for section in &state.sections { menu = menu.push(item(format!("  {}", section.name), Message::Bot(Action::MoveTo(name.clone(), Some(section.id.clone()))))); }
            menu = menu.push(item(tr("  New section…").into(), Message::Bot(Action::NewSection(Some(name.clone())))));
            if section_of(bot).is_some() { menu = menu.push(item(tr("Remove from section").into(), Message::Bot(Action::MoveTo(name.clone(), None)))); }
            menu = menu.push(rule::horizontal(1)).push(item(tr("Delete…").into(), Message::Bot(Action::Delete(name))));
            list = list.push(container(menu).padding(4).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
        }
        }
    }
    if !state.groups.is_empty() {
        let dark = app.dark;
        list = list.push(container(text(tr("GROUP CHATS")).size(11).font(ui::medium()).color(p.ink(0.55))).padding(iced::Padding { top: 12.0, right: 4.0, bottom: 4.0, left: 8.0 }));
        let open = app.current.as_ref().and_then(|c| c.bot.clone());
        for group in &state.groups {
            let selected = open.as_deref() == Some(format!("group:{}", group.id).as_str()) && app.screen == Screen::Chat;
            let names: Vec<String> = group.members.iter().map(|m| state.bots.iter().find(|b| &b.name == m).map_or(m.clone(), |b| b.display_name.clone())).collect();
            let row_content = row![ui::icon("organization", 14, p.muted), column![text(group.name.clone()).size(13), text(clip(&names.join(", "), 30)).size(11).color(p.muted)].spacing(1)].spacing(9).align_y(Alignment::Center);
            let button = button(row_content).padding([5, 8]).width(Fill).on_press(Message::Bot(Action::OpenGroup(group.id.clone(), None)))
                .style(move |t, s| group_row_style(dark, selected, t, s));
            list = list.push(iced::widget::mouse_area(button).on_right_press(Message::Bot(Action::DeleteGroup(group.id.clone(), None))));
        }
    }
    col.push(scrollable(container(list).padding([0, 6])).height(Fill)).into()
}

/// A local group row: the selected row carries the accent at 8% alpha over the quiet button.
fn group_row_style(dark: bool, selected: bool, theme: &iced::Theme, status: button::Status) -> button::Style {
    let mut style = ui::quiet_button(theme, status);
    if selected { style.background = Some(Color { a: 0.08, ..ui::palette(dark).accent }.into()); }
    style
}

fn clip(value: &str, max: usize) -> String {
    if value.chars().count() <= max { value.into() } else { format!("{}…", value.chars().take(max - 1).collect::<String>()) }
}

/// Main area for the BOTS tab: hero, roster cards, and the create/edit/delete dialogs.
pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let state = &app.bots;
    if app.chat.is_remote() || app.connections.config.mode != super::connections::Mode::Local { return remote_view(app); }
    let mut body = column![].spacing(18).max_width(820);
    if let Some(error) = &state.error {
        body = body.push(container(text(error.as_str()).size(12)).padding([8, 12]).width(Fill).style(move |_| ui::panel(Color { a: 0.08, ..p.accent }, 6.0, Some(p.border))));
    } else if let Some(banner) = &app.banner {
        body = body.push(app.banner_view(banner));
    }
    if let Some((name, members)) = &state.group_form {
        body = body.push(text(tr("New group chat")).size(22).font(ui::medium()))
            .push(column![text(tr("Name")).size(12).font(ui::medium()), text_input(tr("Research team"), name).on_input(|v| Message::Bot(Action::GroupName(v))).size(13).padding(8)].spacing(6))
            .push(text(tr("Members · each one replies in turn, in its own voice")).size(12).font(ui::medium()));
        for bot in &state.bots {
            let on = members.contains(&bot.name); let id = bot.name.clone();
            body = body.push(iced::widget::checkbox(on).label(bot.display_name.clone()).on_toggle(move |v| Message::Bot(Action::GroupMember(id.clone(), v))).text_size(13));
        }
        body = body.push(row![Space::new().width(Fill), button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
            button(text(tr("Create group chat")).size(13)).padding([7, 14]).on_press_maybe((!name.trim().is_empty() && members.len() >= 2).then_some(Message::Bot(Action::SaveGroup)))].spacing(8));
        return scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into();
    }
    if let Some(form) = &state.form {
        let title = if form.editing.is_some() { tr("Edit bot") } else { tr("New bot") };
        let field = |label: &'static str, hint: &'static str| column![text(label).size(12).font(ui::medium()), text(hint).size(11).color(p.muted)].spacing(2);
        let can_save = !form.name.trim().is_empty();
        let mut actions = row![Space::new().width(Fill), button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel))].spacing(8);
        if form.editing.is_some() {
            actions = actions.push(button(text(tr("Save and refresh current chat")).size(13)).padding([7, 14]).style(ui::quiet_button)
                .on_press_maybe(form.refresh_profile(app).map(|_| Message::Bot(Action::SaveAndRefresh))));
        }
        actions = actions.push(button(text(if form.editing.is_some() { tr("Save") } else { tr("Create bot") }).size(13)).padding([7, 14]).on_press_maybe(can_save.then_some(Message::Bot(Action::Save))));
        body = body.push(text(title).size(22).font(ui::medium()))
            .push(row![
                column![field(tr("Icon"), tr("An emoji.")), text_input("🤖", &form.emoji).on_input(|v| Message::Bot(Action::Emoji(v))).size(16).padding(8).width(70)].spacing(6),
                column![field(tr("Name"), tr("How you and other agents address it.")), text_input(tr("Research Helper"), &form.name).on_input(|v| Message::Bot(Action::Name(v))).size(13).padding(8)].spacing(6).width(Fill),
            ].spacing(14))
            .push(column![field(tr("Description"), tr("One line shown in the roster.")), text_input(tr("Finds and summarizes papers"), &form.description).on_input(|v| Message::Bot(Action::Description(v))).size(13).padding(8)].spacing(6))
            .push(column![field(if form.editing.is_some() { "SOUL.md" } else { tr("Instructions") }, tr("Its personality and how it should work. Saved to the bot's SOUL.md.")),
                text_editor(&form.soul).on_action(|a| Message::Bot(Action::Soul(a))).height(200).size(13).padding(10)].spacing(6))
            .push(text(tr(super::profiles::INSTRUCTION_SAVE_HINT)).size(12).color(p.muted))
            .push(actions);
        return scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into();
    }
    if let Some(name) = &state.deleting {
        let label = state.bots.iter().find(|b| &b.name == name).map_or(name.clone(), |b| b.display_name.clone());
        let (description, action) = if name.starts_with("group:") {
            (tr("Its conversation moves to Archived sessions."), tr("Delete group"))
        } else {
            (tr("Its chat moves to Archived sessions. Mercury deletes the profile files only when it can verify this bot owns them."), tr("Delete bot"))
        };
        body = body.push(text(crate::tr_format!("Delete {label}?", "确定删除{label}吗？", "確定刪除{label}嗎？")).size(20).font(ui::medium()))
            .push(text(description).size(13).color(p.muted))
            .push(row![button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(action).size(13)).padding([7, 14]).on_press(Message::Bot(Action::ConfirmDelete))].spacing(8));
        return container(body).padding([28, 40]).center_x(Fill).into();
    }
    body = body.push(row![column![text(tr("Bots")).size(40).font(crate::appearance::DISPLAY_FONT).line_height(1.1),
            text(tr("Named agents with their own personality, memory and settings. Each bot keeps one ongoing chat.")).size(13).color(p.muted)].spacing(4).width(Fill),
        button(row![ui::icon("add", 13, Color::WHITE), text(tr("New bot")).size(13).color(Color::WHITE)].spacing(6).align_y(Alignment::Center)).padding([7, 14])
            .on_press(Message::Bot(Action::New)).style(move |_, s| button::Style { background: Some(Color { a: if s == button::Status::Hovered { 0.85 } else { 1.0 }, ..p.accent }.into()),
                text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() })].align_y(Alignment::Center));
    if state.bots.is_empty() {
        body = body.push(container(column![ui::icon("robot", 28, p.muted), text(tr("No bots yet")).size(15).font(ui::medium()),
            text(tr("Create a bot to give an agent a name, a personality and a chat of its own.")).size(13).color(p.muted)].spacing(8).align_x(Alignment::Center))
            .padding(40).center_x(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    for chunk in state.bots.chunks(2) {
        let mut line = row![].spacing(12);
        for bot in chunk {
            let card = column![
                row![avatar(bot, 36, p), column![text(bot.display_name.clone()).size(15).font(ui::medium()), text(format!("@{}", bot.name)).size(11).color(p.muted)].spacing(2)].spacing(10).align_y(Alignment::Center),
                text(if bot.description.is_empty() { tr("No description").to_owned() } else { bot.description.clone() }).size(12).color(p.muted),
                rule::horizontal(1),
                row![button(text(tr("Chat")).size(12)).padding([4, 12]).on_press(Message::Bot(Action::Open(bot.name.clone()))), Space::new().width(Fill),
                    button(text(tr("Edit")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Edit(bot.name.clone()))),
                    button(text(tr("Delete")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Delete(bot.name.clone())))].spacing(4).align_y(Alignment::Center),
            ].spacing(10);
            line = line.push(container(card).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
        }
        if chunk.len() == 1 { line = line.push(Space::new().width(Fill)); }
        body = body.push(line);
    }
    scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into()
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod host_tests {
    use super::*;
    const PROTOCOL: &str = "hermes-gateway-v1";

    fn row(id:&str, name:&str, profile:&str, profile_id:&str)->RemoteGroup {
        RemoteGroup { id:id.into(), name:name.into(), members:vec![], profile:Some(profile.into()), profile_id:Some(profile_id.into()) }
    }
    fn names(rows:&[RemoteGroup])->Vec<String> {
        rows.iter().map(|row| format!("{}@{}({})", row.name, row.profile.as_deref().unwrap_or("-"), row.id)).collect()
    }
    fn route(profile:Option<&str>, stock:bool)->super::super::remote::Route {
        super::super::remote::Route::Remote { profile:profile.map(str::to_owned), origin:"http://127.0.0.1:1".into(),
            stock_base:stock.then(||"http://127.0.0.1:1".to_owned()), token:"fixture".into(), binding:"fixture".into(), tls_ca:None, tls_pin:None }
    }

    #[test]
    fn host_pages_report_the_rows_the_next_offset_and_the_unread_profiles() {
        let page = serde_json::from_value::<HostPage>(json!({"groups":[{"id":"g1","name":"Alpha","profile":"default","profile_id":"p1","members":[]}],
            "next_offset":1,"unread_profiles":["worker"]})).unwrap();
        assert_eq!(page.groups.len(), 1);
        assert_eq!(page.next_offset, Some(1));
        assert_eq!(page.unread_profiles, ["worker"]);
        let empty = serde_json::from_value::<HostPage>(json!({"groups":[]})).unwrap();
        assert_eq!(empty.next_offset, None);
        assert!(empty.unread_profiles.is_empty());
    }

    #[test]
    fn a_full_host_page_is_valid_but_one_extra_group_is_not() {
        let mut page = HostPage::default();
        page.groups = (0..HOST_PAGE).map(|i| row(&i.to_string(), "Team", "alpha", "p1")).collect();
        assert_eq!(next_page(&mut page, 0, &[]), Ok(None));
        page.groups.push(row("extra", "Team", "alpha", "p1"));
        assert!(next_page(&mut page, 0, &[]).is_err());
    }

    #[test]
    fn paging_requires_complete_contiguous_groups_and_stable_profile_coverage() {
        assert!(serde_json::from_value::<HostPage>(json!({})).is_err());
        assert_eq!(next_page(&mut HostPage::default(), 0, &[]), Ok(None));
        assert!(next_page(&mut HostPage::default(), 1, &[]).is_err());
        let mut page = HostPage {
            groups: vec![row("g1", "Team", "alpha", "p1")],
            unread_profiles: vec!["gamma".into(), "beta".into(), "beta".into()],
            next_offset: Some(1),
        };
        assert_eq!(next_page(&mut page, 0, &[]), Ok(Some(1)));
        let unread = page.unread_profiles.clone();
        assert_eq!(unread, ["beta", "gamma"]);
        for next in [0, 1, 3] {
            page.next_offset = Some(next);
            assert!(next_page(&mut page, 1, &unread).is_err());
        }
        page.next_offset = None;
        assert_eq!(next_page(&mut page, 1, &unread), Ok(None));
        assert!(next_page(&mut page, 1, &[]).is_err());
        page.unread_profiles.clear();
        assert!(next_page(&mut page, 1, &unread).is_err());
        page.unread_profiles.push("alpha".into());
        assert!(next_page(&mut page, 0, &[]).is_err());
    }

    #[test]
    fn an_incomplete_group_listing_preserves_the_previous_roster_until_refresh() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let _ = remote_app(&mut app);
            let key = app.chat.route_key().unwrap();
            let epoch = app.run_id;
            let revision = app.bots.remote_revision;
            let reply = |result| Action::RemoteGroupsLoaded(key.clone(), epoch, revision, result);
            let rows = vec![row("g1","Team","alpha","p1"), row("g1","Team","beta","p2")];
            let _ = update_remote(&mut app, reply(Ok(GroupListing::Host { rows, unread: vec![] })));
            let mut stalled = HostPage { next_offset: Some(1), ..Default::default() };
            let error = next_page(&mut stalled, 1, &[]).unwrap_err();
            let _ = update_remote(&mut app, reply(Err(error)));
            assert!(app.bots.error.is_some());
            assert_eq!(names(&app.bots.remote_groups), ["Team@alpha(g1)", "Team@beta(g1)"]);
            let _ = update_remote(&mut app, reply(Ok(GroupListing::Host { rows: vec![], unread: vec!["beta".into()] })));
            assert_eq!(names(&app.bots.remote_groups), ["Team@beta(g1)"]);
            let _ = update_remote(&mut app, reply(Ok(GroupListing::Host { rows: vec![], unread: vec![] })));
            assert!(app.bots.remote_groups.is_empty());
        });
    }

    #[test]
    fn only_a_refusal_falls_back_to_the_profile_list() {
        for reason in [Some("method_not_found"), Some("unsupported_method"), Some("unsupported_control"), Some("permission_denied")] {
            assert!(host_listing_unavailable(reason), "{reason:?}");
        }
        for reason in [None, Some("internal_error"), Some("invalid_params")] {
            assert!(!host_listing_unavailable(reason), "{reason:?}");
        }
    }

    #[test]
    fn a_profile_named_unread_keeps_its_last_rows_until_a_later_listing_reads_it() {
        let mut cache = Default::default();
        let first = merge_host_groups(&mut cache, vec![row("g1","Team","alpha","p1"), row("g2","Team","beta","p2")], &[]);
        assert_eq!(names(&first), ["Team@alpha(g1)", "Team@beta(g2)"], "repeated names stay two rows");
        let partial = merge_host_groups(&mut cache, vec![row("g1","Team renamed","alpha","p1")], &["beta".into()]);
        assert_eq!(names(&partial), ["Team@beta(g2)", "Team renamed@alpha(g1)"], "the unread profile keeps what was seen");
        let confirmed = merge_host_groups(&mut cache, vec![row("g1","Team renamed","alpha","p1")], &[]);
        assert_eq!(names(&confirmed), ["Team renamed@alpha(g1)"], "a readable profile that no longer lists a group drops it");
    }

    #[test]
    fn one_owning_profile_lists_a_group_once() {
        let mut cache = Default::default();
        let repeated = merge_host_groups(&mut cache, vec![row("g1","Team","alpha","p1"), row("g1","Team","alpha","p1")], &[]);
        assert_eq!(repeated.len(), 1);
        let shared_id = merge_host_groups(&mut cache, vec![row("g1","Team","alpha","p1"), row("g1","Team","beta","p2")], &[]);
        assert_eq!(shared_id.len(), 2, "the same id on two profiles is two rooms");
    }

    #[test]
    fn a_group_from_another_profile_names_it_so_repeated_names_stay_apart() {
        assert_eq!(group_label(&row("g1","Team","worker","p1"), Some("worker")), "Team");
        assert_eq!(group_label(&row("g2","Team","studio","p2"), Some("worker")), "Team \u{00b7} studio");
        assert_eq!(group_label(&row("g3","Team","default","p3"), Some("worker")), "Team \u{00b7} default");
        assert_eq!(group_label(&row("g4","Team","default","p4"), None), "Team");
        assert!(same_profile(&row("g1","Team","worker","p1"), Some("worker")));
        assert!(!same_profile(&row("g2","Team","studio","p2"), Some("worker")));
        let unowned = RemoteGroup { profile:None, profile_id:None, ..row("g5","Team","","") };
        assert!(!same_profile(&unowned, Some("worker")), "an unowned row is withheld on a named route");
        assert!(same_profile(&unowned, None), "a window that serves no named profile still reads it");
    }

    #[test]
    fn the_roster_note_names_only_the_profiles_it_could_not_read() {
        assert_eq!(unread_note(&[]), None);
        assert_eq!(unread_note(&["worker".into(), "studio".into()]).unwrap(), "Showing the last known groups for: worker, studio");
    }

    fn remote_app_on(app: &mut Mercury, profile: Option<&str>, stock: bool) -> String {
        let route = route(profile, stock);
        let key = route.view_key().unwrap();
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.chat.connection = Some(super::super::remote::Connection::new(root, route, app.config.clone()));
        app.run_id = 7;
        app.bots.remote_revision = 3;
        app.bots.remote_key = key.clone();
        key
    }
    fn remote_app(app: &mut Mercury) -> String { remote_app_on(app, None, false) }
    fn group_row(id:&str, name:&str, profile:Option<&str>)->RemoteGroup {
        RemoteGroup { id:id.into(), name:name.into(), members:vec![], profile:profile.map(str::to_owned), profile_id:None }
    }

    #[test]
    fn a_roster_reply_lands_only_for_its_connection_generation_and_revision() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app(&mut app);
            let listing = || Ok(GroupListing::Host { rows: vec![row("g1", "Team", "alpha", "p1")], unread: vec![] });
            let bots = || Ok(json!({"bots":[{"id":"b1","name":"ada","display_name":"Ada"}]}));
            for (epoch, revision, reply, lands) in [
                (7, 3, key.clone(), true),
                (8, 3, key.clone(), false),
                (7, 4, key.clone(), false),
                (7, 3, "other".to_owned(), false),
            ] {
                app.bots.remote_groups.clear();
                app.bots.remote_bots.clear();
                let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(reply.clone(), epoch, revision, listing()));
                let _ = update_remote(&mut app, Action::RemoteLoaded(reply.clone(), epoch, revision, true, bots()));
                assert_eq!(!app.bots.remote_groups.is_empty(), lands, "groups: epoch {epoch}, revision {revision}, reply key {reply}");
                assert_eq!(!app.bots.remote_bots.is_empty(), lands, "bots: epoch {epoch}, revision {revision}, reply key {reply}");
            }
        });
    }

    #[test]
    fn the_remote_roster_actions_reach_their_work() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_refresh(&mut app);
            assert!(app.bots.error.is_some(), "a refresh without a gateway says so");
            app.bots.error = None;
            app.running = true;
            let _ = remote_open(&mut app, "g1".into(), false, None);
            assert!(app.bots.error.is_some(), "opening during a turn is refused");
            for action in [Action::Open("b1".into()), Action::OpenGroup("g1".into(), None)] {
                app.bots.error = None;
                let _ = update_remote(&mut app, action);
                assert!(app.bots.error.is_some(), "a row open during a turn is refused");
            }
            app.running = false;
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::RemoteRefresh);
            assert!(app.bots.error.is_some(), "the refresh arm runs");
            let _ = update_remote(&mut app, Action::NewGroup);
            assert!(app.bots.group_form.is_some(), "the new-group arm runs");
            app.bots.remote_key = "kept".into();
            app.bots.remote_unread = vec!["worker".into()];
            app.bots.clear_remote();
            assert!(app.bots.remote_key.is_empty() && app.bots.remote_unread.is_empty() && app.bots.group_form.is_none());
        });
    }

    #[test]
    fn a_group_from_another_profile_is_refused_without_switching_the_chat() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app(&mut app);
            let before = app.chat.connection.clone().unwrap();
            let _ = remote_open(&mut app, "g1".into(), false, Some("worker".into()));
            assert!(app.bots.error.is_some(), "a foreign row is refused");
            assert!(std::sync::Arc::ptr_eq(app.chat.connection.as_ref().unwrap(), &before), "the open chat stays usable");
            app.bots.error = None;
            let _ = remote_open(&mut app, "g1".into(), false, Some("default".into()));
            assert!(app.bots.error.is_none(), "the served profile is addressed");
        });
    }

    #[test]
    fn a_duplicate_group_id_is_read_from_the_profile_that_owns_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app(&mut app);
            let mut foreign = row("g1", "Alpha foreign", "studio", "p2");
            foreign.members = vec![RemoteMember { id: "b1".into(), display_name: "Ada".into() }];
            let mut local = row("g1", "Local only", "default", "p1");
            local.members = vec![RemoteMember { id: "b2".into(), display_name: "Bo".into() }];
            app.bots.remote_groups = vec![foreign, local];
            app.bots.remote_bots = vec![
                RemoteBot { id:"b1".into(), name:"ada".into(), display_name:"Ada".into(), emoji:String::new(), description:String::new() },
                RemoteBot { id:"b2".into(), name:"bo".into(), display_name:"Bo".into(), emoji:String::new(), description:String::new() },
            ];
            let _ = update_remote(&mut app, Action::EditGroup("g1".into(), Some("studio".into())));
            assert!(app.bots.error.is_some() && app.bots.group_form.is_none(), "a foreign row is not edited");
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::EditGroup("g1".into(), Some("default".into())));
            let form = app.bots.group_form.as_ref().unwrap();
            assert_eq!(form.0, "Local only");
            assert!(form.1.contains("b2") && form.1.len() == 1);
            assert_eq!(app.bots.remote_editing.as_ref().unwrap().profile.as_deref(), Some("default"));
            let audience = Some(mercury_library::RosterAudience::Group { group_id: "g1".into() });
            let groups = app.bots.remote_groups.clone();
            assert!(selected_group(&groups[1], &audience, Some("default")), "the active profile's row is selected");
            assert!(!selected_group(&groups[0], &audience, Some("default")), "the same id on another profile is not");
            let shown = crate::profiles::tests::text_labels(remote_sidebar(&app));
            assert_eq!(shown.iter().filter(|label| *label == "Edit").count(), 1, "{shown:?}");
            app.bots.remote_editing = Some(GroupKey { id: "g1".into(), profile: Some("studio".into()) });
            app.bots.group_form = Some(("Stale".into(), Default::default()));
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::SaveGroup);
            assert!(app.bots.error.is_some(), "a stale edit target is refused before writing");
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::DeleteGroup("g1".into(), Some("studio".into())));
            assert!(app.bots.error.is_some() && app.bots.remote_deleting.is_none(), "a foreign row is not deleted");
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::DeleteGroup("g1".into(), Some("default".into())));
            assert_eq!(app.bots.remote_deleting.as_ref().unwrap().profile.as_deref(), Some("default"));
            app.bots.remote_deleting = Some(GroupKey { id: "g1".into(), profile: Some("studio".into()) });
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::ConfirmDelete);
            assert!(app.bots.error.is_some(), "a stale delete target is refused before writing");
            app.bots.group_form = None;
            app.bots.remote_editing = None;
            app.bots.remote_deleting = Some(GroupKey { id: "g1".into(), profile: Some("default".into()) });
            app.bots.error = None;
            let labels = crate::profiles::tests::text_labels(remote_view(&app));
            assert!(labels.iter().any(|label| label.contains("Local only")), "{labels:?}");
        });
    }

    #[test]
    fn the_remote_roster_draws_each_group_with_its_profile() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app(&mut app);
            app.bots.remote_groups = vec![row("g1", "Team", "default", "p1"), row("g2", "Team", "studio", "p2")];
            app.bots.remote_unread = vec!["studio".into()];
            let labels = crate::profiles::tests::text_labels(remote_sidebar(&app));
            assert!(labels.iter().any(|label| label == "Team"), "{labels:?}");
            assert!(labels.iter().any(|label| label == "Team \u{00b7} studio"), "{labels:?}");
            assert!(labels.iter().any(|label| label.contains("Showing the last known groups")), "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Edit").count(), 1, "only the row this window owns can be edited: {labels:?}");
        });
    }

    #[tokio::test]
    async fn a_host_listing_falls_back_only_when_the_gateway_refuses_it() {
        use axum::{Json, Router, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let scenario = Arc::new(Mutex::new("refuse"));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket": "fixture"})) }))
            .route("/api/ws", get({
                let calls = calls.clone();
                let scenario = scenario.clone();
                move |ws: WebSocketUpgrade| {
                    let calls = calls.clone();
                    let scenario = scenario.clone();
                    async move {
                        ws.protocols([PROTOCOL]).on_upgrade(move |mut socket| {
                            let calls = calls.clone();
                            let scenario = scenario.clone();
                            async move {
                                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                                    let request: Value = serde_json::from_str(&text).unwrap();
                                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                                    calls.lock().unwrap().push(method.clone());
                                    let reply = match method.as_str() {
                                        "groups.list_all" if *scenario.lock().unwrap() == "refuse" => json!({"jsonrpc":"2.0","id":request["id"],
                                            "error":{"code":4403,"message":"refused","data":{"reason":"permission_denied"}}}),
                                        "groups.list_all" if *scenario.lock().unwrap() == "broken" => json!({"jsonrpc":"2.0","id":request["id"],
                                            "error":{"code":-32603,"message":"broken","data":{"reason":"internal_error"}}}),
                                        "groups.list_all" => {
                                            let offset = request["params"]["offset"].as_u64().unwrap();
                                            let mode = *scenario.lock().unwrap();
                                            let owner = if mode == "moved" { 0 } else { offset };
                                            let next = (offset == 0 || mode == "endless").then_some(offset + 1);
                                            json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                                "groups":[{"id":"same","name":"Team","profile":format!("profile{owner}"),"profile_id":format!("p{owner}")}],
                                                "next_offset":next}})
                                        }
                                        "groups.list" => json!({"jsonrpc":"2.0","id":request["id"],"result":{"groups":[{"id":"g1","name":"Team"}]}}),
                                        _ => json!({"jsonrpc":"2.0","id":request["id"],
                                            "error":{"code":-32601,"message":"missing","data":{"reason":"method_not_found"}}}),
                                    };
                                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                                }
                            }
                        })
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let conn = super::super::remote::Connection::new(root.path().to_owned(), super::super::remote::Route::Remote {
            profile: None, origin, stock_base: None, token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, Default::default());
        match list_groups(conn.clone()).await.unwrap() {
            GroupListing::Scoped(rows) => assert_eq!(rows.len(), 1, "a refused host listing keeps the profile list"),
            GroupListing::Host { .. } => panic!("a refused host listing is not host coverage"),
        }
        for mode in ["broken", "moved", "endless"] {
            *scenario.lock().unwrap() = mode;
            assert!(list_groups(conn.clone()).await.is_err(), "{mode} must not replace cached rooms");
        }
        *scenario.lock().unwrap() = "complete";
        let GroupListing::Host { rows, .. } = list_groups(conn.clone()).await.unwrap() else { panic!("missing host listing") };
        assert_eq!(names(&rows), ["Team@profile0(same)", "Team@profile1(same)"]);
        assert_eq!(calls.lock().unwrap().iter().filter(|method| *method == "groups.list").count(), 1,
            "the fallback ran once, for the refusal only");
        conn.close();
        server.abort();
    }

    fn scoped_listing(id:&str, name:&str)->Result<GroupListing, String> {
        Ok(GroupListing::Scoped(vec![serde_json::from_value::<RemoteGroup>(json!({"id":id,"name":name})).unwrap()]))
    }

    /// A `groups.list` row arrives without a profile. On a named route it belongs to the
    /// connection that listed it, so Edit opens that row instead of reporting it is `default`'s.
    #[test]
    fn a_scoped_group_on_a_named_route_is_edited_on_that_profile() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app_on(&mut app, Some("worker"), true);
            let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(key, 7, 3, scoped_listing("g1", "Local")));
            let listed = app.bots.remote_groups.first().cloned().expect("the scoped row is listed");
            assert_eq!(listed.profile.as_deref(), Some("worker"), "the listing's own connection owns the row");
            let labels = crate::profiles::tests::text_labels(remote_sidebar(&app));
            assert!(labels.iter().any(|label| label == "Local"), "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Edit").count(), 1, "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Delete").count(), 1, "{labels:?}");
            let _ = update_remote(&mut app, Action::EditGroup("g1".into(), listed.profile.clone()));
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
            assert_eq!(app.bots.group_form.as_ref().map(|form| form.0.as_str()), Some("Local"), "the row's own name reaches the form");
            assert_eq!(app.bots.remote_editing.as_ref().and_then(|key| key.profile.as_deref()), Some("worker"), "the edit carries the row's owner");
            let _ = update_remote(&mut app, Action::SaveGroup);
            assert!(app.bots.remote_busy, "the save is written on the row's profile");
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
        });
    }

    /// The same row's Delete opens its confirmation and lets the write through on its profile.
    #[test]
    fn a_scoped_group_on_a_named_route_is_deleted_on_that_profile() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app_on(&mut app, Some("worker"), true);
            let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(key, 7, 3, scoped_listing("g1", "Local")));
            let listed = app.bots.remote_groups.first().cloned().expect("the scoped row is listed");
            let _ = update_remote(&mut app, Action::DeleteGroup("g1".into(), listed.profile.clone()));
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
            assert_eq!(app.bots.remote_deleting.as_ref().and_then(|key| key.profile.as_deref()), Some("worker"), "the confirmation carries the row's owner");
            let labels = crate::profiles::tests::text_labels(remote_view(&app));
            assert!(labels.iter().any(|label| label == "Delete Local?"), "{labels:?}");
            let _ = update_remote(&mut app, Action::ConfirmDelete);
            assert!(app.bots.remote_busy, "the delete is written on the row's profile");
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
        });
    }

    /// Moving the window to another profile leaves the row it listed no actionable path.
    #[test]
    fn switching_profiles_withholds_the_actions_of_the_previous_rosters_rows() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app_on(&mut app, Some("worker"), true);
            app.bots.remote_groups = vec![group_row("g1", "Local", Some("worker"))];
            let _ = remote_app_on(&mut app, Some("studio"), true);
            let before = app.chat.connection.clone().unwrap();
            let _ = remote_open(&mut app, "g1".into(), false, Some("worker".into()));
            assert!(app.bots.error.is_some(), "a row from the previous profile is not opened");
            assert!(std::sync::Arc::ptr_eq(app.chat.connection.as_ref().unwrap(), &before), "the chat the window now serves stays usable");
            for stale in [Action::EditGroup("g1".into(), Some("worker".into())), Action::DeleteGroup("g1".into(), Some("worker".into()))] {
                app.bots.error = None;
                let _ = update_remote(&mut app, stale);
                assert!(app.bots.error.is_some(), "a stale row offers no action");
            }
            assert!(app.bots.group_form.is_none() && app.bots.remote_deleting.is_none(), "neither form opened");
            app.bots.group_form = Some(("Local".into(), Default::default()));
            app.bots.remote_editing = Some(GroupKey { id: "g1".into(), profile: Some("worker".into()) });
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::SaveGroup);
            assert!(app.bots.error.is_some() && !app.bots.remote_busy, "a stale edit is not written");
            app.bots.group_form = None;
            app.bots.remote_editing = None;
            app.bots.remote_deleting = Some(GroupKey { id: "g1".into(), profile: Some("worker".into()) });
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::ConfirmDelete);
            assert!(app.bots.error.is_some() && !app.bots.remote_busy, "a stale delete is not written");
            let labels = crate::profiles::tests::text_labels(remote_sidebar(&app));
            assert_eq!(labels.iter().filter(|label| *label == "Edit").count(), 0, "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Delete").count(), 0, "{labels:?}");
        });
    }

    /// A row the panel listed under the previous profile keeps its own action; after the window
    /// moves, that action names no profile this route serves and is refused before any request.
    #[test]
    fn a_retained_row_from_the_previous_profile_is_not_opened() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app_on(&mut app, None, true);
            let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(key, 7, 3, scoped_listing("g1", "Team")));
            let retained = app.bots.remote_groups.first().expect("the default row is listed").profile.clone();
            assert!(retained.is_none(), "the default route stamps no profile on its own row");
            let key = remote_app_on(&mut app, Some("worker"), true);
            let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(key, 7, 3, scoped_listing("g1", "Local")));
            assert_eq!(app.bots.remote_groups.first().and_then(|row| row.profile.as_deref()), Some("worker"), "worker lists its own g1");
            let before = app.chat.connection.clone().unwrap();
            let serial = app.bots.remote_open;
            let _ = remote_open(&mut app, "g1".into(), false, retained);
            assert!(app.bots.error.is_some(), "the row the previous profile listed is not opened");
            assert_eq!(app.bots.remote_open, serial, "a refused open does not move the serial");
            assert!(std::sync::Arc::ptr_eq(app.chat.connection.as_ref().unwrap(), &before), "the chat the window serves stays usable");
        });
    }

    /// A bot row is listed by this connection, so its open carries no profile and still proceeds.
    #[test]
    fn a_bot_row_opens_without_a_profile_on_a_named_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            remote_app_on(&mut app, Some("worker"), true);
            let serial = app.bots.remote_open;
            let _ = update_remote(&mut app, Action::Open("b1".into()));
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
            assert_eq!(app.bots.remote_open, serial.wrapping_add(1), "a bot opens on the connection that listed it");
        });
    }

    /// A row whose owner cannot be established is withheld, never sent to `default` for it.
    #[test]
    fn an_unowned_row_on_a_named_route_withholds_its_actions() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app_on(&mut app, Some("worker"), true);
            app.bots.remote_groups = vec![group_row("g1", "Local", None)];
            let labels = crate::profiles::tests::text_labels(remote_sidebar(&app));
            assert!(labels.iter().any(|label| label == "Local"), "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Edit").count(), 0, "{labels:?}");
            assert_eq!(labels.iter().filter(|label| *label == "Delete").count(), 0, "{labels:?}");
            let _ = update_remote(&mut app, Action::EditGroup("g1".into(), None));
            assert!(app.bots.error.is_some() && app.bots.group_form.is_none(), "the edit names no owner to write on");
            app.bots.error = None;
            let _ = update_remote(&mut app, Action::DeleteGroup("g1".into(), None));
            assert!(app.bots.error.is_some() && app.bots.remote_deleting.is_none(), "the delete names no owner to write on");
            app.bots.error = None;
            let serial = app.bots.remote_open;
            let _ = update_remote(&mut app, Action::OpenGroup("g1".into(), None));
            assert!(app.bots.error.is_some(), "the open names no owner to address");
            assert_eq!(app.bots.remote_open, serial, "a refused open does not move the serial");
        });
    }

    /// The refusal names the profile the window serves and the row it cannot reach, for a row with
    /// an owner and for a row listed without one.
    #[test]
    fn an_open_refusal_names_the_served_profile_and_the_row() {
        assert_eq!(open_refusal(Some("studio"), Some("worker")), "This window serves worker. Open studio's window to reach its group.");
        assert_eq!(open_refusal(Some("studio"), None), "This window serves default. Open studio's window to reach its group.");
        assert_eq!(open_refusal(None, Some("worker")), "This window serves worker. That group is listed without a profile, so it opens only from its own profile's window.");
        assert_eq!(open_refusal(None, None), "This window serves default. That group is listed without a profile, so it opens only from its own profile's window.");
    }

    /// The remote group form takes a member on check and drops it on uncheck, one press at a time.
    #[test]
    fn the_remote_group_form_adds_and_removes_members() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = update_remote(&mut app, Action::GroupMember("b1".into(), true));
            assert!(app.bots.group_form.is_none(), "a press with no form open is ignored");
            let _ = update_remote(&mut app, Action::NewGroup);
            for id in ["b1", "b2"] {
                let _ = update_remote(&mut app, Action::GroupMember(id.into(), true));
            }
            assert_eq!(app.bots.group_form.as_ref().unwrap().1.len(), 2, "both checked members are added");
            let _ = update_remote(&mut app, Action::GroupMember("b1".into(), false));
            let members = app.bots.group_form.as_ref().unwrap().1.clone();
            assert!(!members.contains("b1") && members.contains("b2"), "only the unchecked member is dropped: {members:?}");
        });
    }

    /// Leaving the roster closes the form, clears the busy flag and moves the write serial, so the
    /// write it left in flight can no longer land.
    #[test]
    fn leaving_the_remote_roster_closes_the_form_and_invalidates_the_pending_write() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app(&mut app);
            app.bots.roster = true; app.bots.menu = true;
            app.bots.group_form = Some(("Team".into(), Default::default()));
            app.bots.remote_editing = Some(GroupKey { id: "g1".into(), profile: None });
            app.bots.remote_deleting = Some(GroupKey { id: "g1".into(), profile: None });
            app.bots.remote_busy = true; app.bots.remote_write = 5; app.bots.remote_open = 3;
            app.screen = Screen::Bots;
            let _ = update_remote(&mut app, Action::Roster(false));
            assert!(!app.bots.roster && !app.bots.menu, "the roster is left");
            assert!(app.bots.group_form.is_none() && app.bots.remote_editing.is_none() && app.bots.remote_deleting.is_none(), "the form is closed");
            assert!(!app.bots.remote_busy, "the busy flag is cleared");
            assert_eq!(app.screen, Screen::Chat, "the panel closes");
            assert_eq!(app.bots.remote_write, 6, "the pending write serial moves");
            assert_eq!(app.bots.remote_open, 4, "the pending open serial moves");
            assert_eq!(app.bots.remote_revision, 3, "leaving does not re-list");
            let _ = update_remote(&mut app, Action::RemoteSaved(key, 7, 5, false, "g1".into(), Ok(json!({"group":{"scope_id":"s1"}}))));
            assert_eq!(app.bots.remote_revision, 3, "the write left in flight no longer lands");
            assert!(app.banner.is_none(), "and it announces nothing");
        });
    }

    /// Leaving the roster during a turn that is scoped to it is refused, so the form stays open.
    #[test]
    fn leaving_the_roster_during_a_turn_keeps_the_remote_form() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app(&mut app);
            app.running = true; app.bots.roster = true;
            app.bots.group_form = Some(("Team".into(), Default::default()));
            app.chat.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "g1".into() });
            let _ = update_remote(&mut app, Action::Roster(false));
            assert!(app.bots.roster && app.bots.group_form.is_some(), "the roster and its form stay open");
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("Wait for the current turn before changing scope."), "the refusal explains itself");
            app.banner = None;
            app.bots.roster = false;
            let _ = update_remote(&mut app, Action::Roster(true));
            assert!(app.bots.roster, "entering the roster is not the change the turn forbids");
            assert!(app.banner.is_none(), "and it says nothing");
        });
    }

    /// Cancelling closes the form, clears the busy flag and moves the write serial, so the write it
    /// abandoned can no longer land.
    #[test]
    fn cancelling_the_remote_form_invalidates_the_pending_write() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app(&mut app);
            app.bots.group_form = Some(("Team".into(), Default::default()));
            app.bots.remote_editing = Some(GroupKey { id: "g1".into(), profile: None });
            app.bots.remote_deleting = Some(GroupKey { id: "g1".into(), profile: None });
            app.bots.remote_busy = true; app.bots.remote_write = 5; app.bots.error = Some("kept".into());
            app.screen = Screen::Bots;
            let _ = update_remote(&mut app, Action::Cancel);
            assert!(app.bots.group_form.is_none() && app.bots.remote_editing.is_none() && app.bots.remote_deleting.is_none(), "the form is closed");
            assert!(!app.bots.remote_busy && app.bots.error.is_none(), "the busy flag and the error clear");
            assert_eq!(app.screen, Screen::Chat, "the panel closes");
            assert_eq!(app.bots.remote_write, 6, "the pending write serial moves");
            let _ = update_remote(&mut app, Action::RemoteSaved(key, 7, 5, false, "g1".into(), Ok(json!({"group":{"scope_id":"s1"}}))));
            assert_eq!(app.bots.remote_revision, 3, "the abandoned write no longer lands");
            assert!(app.banner.is_none(), "and it announces nothing");
        });
    }

    /// A landed write announces the Teams setup only for a create the gateway scoped, and closes a
    /// roster only when the delete removed that roster.
    #[test]
    fn a_landed_roster_write_announces_only_a_created_scope() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = remote_app(&mut app);
            let notice = "Group created. An administrator must register its scope and grant access in Teams.";
            let scoped = json!({"group":{"scope_id":"scope-1"}});
            let unscoped = json!({"group":{"name":"Team"}});
            let announced = |app: &Mercury| app.banner.as_ref().map(|banner| banner.text.clone());
            let _ = remote_saved(&mut app, false, "g1".into(), &scoped);
            assert_eq!(announced(&app), Some(notice.to_owned()), "a create with a scope announces the Teams step");
            assert_eq!(app.bots.remote_revision, 4, "a landed write re-lists the roster");
            for (label, deleted, editing, value) in [
                ("a create without a scope", false, false, &unscoped),
                ("an edit", false, true, &scoped),
                ("a delete", true, false, &scoped),
            ] {
                app.banner = None;
                app.bots.remote_editing = editing.then(|| GroupKey { id: "g1".into(), profile: None });
                let _ = remote_saved(&mut app, deleted, "g1".into(), value);
                assert_eq!(announced(&app), None, "{label} announces nothing");
                assert!(app.bots.remote_editing.is_none(), "{label} closes the form");
            }
            app.chat.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "g1".into() });
            let _ = remote_saved(&mut app, false, "g1".into(), &unscoped);
            assert!(app.chat.roster_audience.is_some(), "a create keeps the open roster");
            let _ = remote_saved(&mut app, true, "g2".into(), &unscoped);
            assert!(app.chat.roster_audience.is_some(), "deleting another group keeps it");
            let _ = remote_saved(&mut app, true, "g1".into(), &unscoped);
            assert!(app.chat.roster_audience.is_none(), "deleting the open roster closes it");
        });
    }

    /// A roster write reply refreshes only when it names this route and the write in flight; an
    /// older generation, another route or an older serial changes nothing.
    #[test]
    fn a_stale_roster_write_reply_refreshes_only_for_this_route_and_serial() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let key = remote_app(&mut app);
            app.bots.remote_write = 5; app.bots.remote_busy = true;
            let _ = update_remote(&mut app, Action::RemoteSaved(key.clone(), 8, 5, false, "g1".into(), Ok(json!({}))));
            assert!(!app.bots.remote_busy, "the reply to the write in flight clears the busy flag");
            assert_eq!(app.bots.remote_revision, 4, "and re-lists the roster");
            for (label, reply, serial) in [("another route", "other".to_owned(), 5), ("an older serial", key.clone(), 4)] {
                app.bots.remote_busy = true; app.bots.remote_revision = 3; app.bots.remote_write = 5;
                let _ = update_remote(&mut app, Action::RemoteSaved(reply, 7, serial, false, "g1".into(), Ok(json!({}))));
                assert!(app.bots.remote_busy, "{label} leaves the pending write alone");
                assert_eq!(app.bots.remote_revision, 3, "{label} does not re-list");
                assert_eq!(app.bots.remote_write, 5, "{label} keeps the write serial");
            }
        });
    }

    /// The selected local group row carries the accent at 8% alpha over the quiet button.
    #[test]
    fn the_selected_local_group_row_is_tinted_at_eight_percent() {
        let theme = iced::Theme::Dark;
        let selected = group_row_style(false, true, &theme, button::Status::Active);
        let Some(iced::Background::Color(tint)) = selected.background else { panic!("a selected row is tinted") };
        assert_eq!(tint.a, 0.08, "the tint is the accent at 8% alpha");
        assert_eq!(tint.r, ui::palette(false).accent.r, "the tint is the theme's accent");
        assert!(group_row_style(false, false, &theme, button::Status::Active).background.is_none(), "an unselected row keeps the quiet button");
    }

    /// On a shared stock host serving two profiles with repeated group names, selecting either
    /// authorized row opens its exact room in the owning profile, a refusal leaves the current chat
    /// untouched, and a scoped client sees no sibling rows.
    #[tokio::test]
    async fn shared_host_opens_authorized_sibling_group_and_keeps_chat_on_refusal() {
        use axum::{Json, Router, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
        use std::sync::{Arc, Mutex};

        let opened_calls = Arc::new(Mutex::new(Vec::<(Option<String>, String)>::new()));
        let scoped = Arc::new(Mutex::new(false));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket": "fixture"})) }))
            .route("/api/ws", get({
                let opened_calls = opened_calls.clone();
                let scoped = scoped.clone();
                move |ws: WebSocketUpgrade| {
                    let opened_calls = opened_calls.clone();
                    let scoped = scoped.clone();
                    async move {
                        ws.protocols([PROTOCOL]).on_upgrade(move |mut socket| {
                            let opened_calls = opened_calls.clone();
                            let scoped = scoped.clone();
                            async move {
                                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                                    let request: Value = serde_json::from_str(&text).unwrap();
                                    let method = request["method"].as_str().unwrap_or_default();
                                    let params = &request["params"];
                                    let profile = params["profile"].as_str().map(str::to_owned);
                                    let reply = match method {
                                        "groups.list_all" if *scoped.lock().unwrap() => json!({"jsonrpc":"2.0","id":request["id"],
                                            "error":{"code":4403,"message":"refused","data":{"reason":"permission_denied"}}}),
                                        "groups.list_all" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                            "groups":[
                                                {"id":"g-default","name":"Team","profile":"default","profile_id":"p-default"},
                                                {"id":"g-worker","name":"Team","profile":"worker","profile_id":"p-worker"},
                                                {"id":"g-denied","name":"Secret","profile":"worker","profile_id":"p-worker"}
                                            ],
                                            "next_offset":null,"unread_profiles":[]}}),
                                        "groups.list" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                            "groups":[{"id":"g-default","name":"Team"}]}}),
                                        "groups.open" => {
                                            let gid = params["group_id"].as_str().unwrap_or_default().to_owned();
                                            opened_calls.lock().unwrap().push((profile.clone(), gid.clone()));
                                            match (profile.as_deref(), gid.as_str()) {
                                                (None, "g-default") => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                                    "session_id":"session-default","group":{"id":"g-default","name":"Team"}}}),
                                                (Some("worker"), "g-worker") => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                                    "session_id":"session-worker","group":{"id":"g-worker","name":"Team"}}}),
                                                _ => json!({"jsonrpc":"2.0","id":request["id"],
                                                    "error":{"code":4403,"message":"Permission denied","data":{"reason":"permission_denied"}}}),
                                            }
                                        }
                                        _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                                    };
                                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                                }
                            }
                        })
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (mut app, _boot) = Mercury::new();
        let dir = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(dir.path()).unwrap();
        let root = library.root().to_owned();
        app.library = Some(library);
        super::super::gateway_oauth::save_stock_fixture_login(&root, &origin);
        app.connections.config.mode = super::super::connections::Mode::Remote;
        app.connections.config.url = origin.clone();
        app.connections.stock_profiles = vec![
            super::super::remote::StockProfile { name: "default".into(), model: None },
            super::super::remote::StockProfile { name: "worker".into(), model: None },
        ];
        let default_route = super::super::remote::Route::remote(&root, &origin, "").unwrap();
        assert!(default_route.is_stock());
        let default_key = default_route.view_key().unwrap();
        let default_conn = app.pooled_gateway(root.clone(), default_route.clone());
        app.chat.connection = Some(default_conn.clone());
        app.bots.roster = true;
        app.bots.remote_key = default_key.clone();
        app.bots.remote_revision = 3;
        app.run_id = 7;

        // 1. Host listing shows both profiles' repeated "Team" rows.
        let listing = list_groups(default_conn.clone()).await.unwrap();
        let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(default_key.clone(), 7, 3, Ok(listing)));
        assert_eq!(names(&app.bots.remote_groups), ["Secret@worker(g-denied)", "Team@default(g-default)", "Team@worker(g-worker)"]);

        // 2. Selecting default's "Team" opens session-default on default.
        let (target_conn, target_profile, close_after) = open_target(&app, &default_conn, false, Some("default")).unwrap();
        assert_eq!(target_profile, None);
        assert!(!close_after);
        let default_reply = target_conn.request("groups.open", json!({"group_id": "g-default"})).await;
        app.bots.remote_open = 1;
        let _ = update_remote(&mut app, Action::RemoteOpened(default_key.clone(), default_key.clone(), None, 7, 1, false, "g-default".into(), default_reply));
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        assert_eq!(app.connections.stock_profile(), "default");
        assert_eq!(app.chat.roster_audience, Some(mercury_library::RosterAudience::Group { group_id: "g-default".into() }));

        // 3. Selecting worker's "Team" sends groups.open to worker and switches to session-worker.
        let active_key = app.chat.route_key().unwrap();
        let active_conn = app.chat.connection().unwrap();
        let epoch = app.run_id;
        app.bots.remote_key = active_key.clone();
        let (worker_conn, target_profile, close_after) = open_target(&app, &active_conn, false, Some("worker")).unwrap();
        assert_eq!(target_profile.as_deref(), Some("worker"));
        assert_eq!(worker_conn.route.profile(), Some("worker"));
        assert!(close_after);
        let worker_key = worker_conn.route.view_key().unwrap();
        assert_ne!(worker_key, active_key);
        let worker_reply = worker_conn.request("groups.open", json!({"group_id": "g-worker"})).await;
        worker_conn.close();
        app.bots.remote_open = app.bots.remote_open.wrapping_add(1);
        let serial = app.bots.remote_open;
        // A late success from a different route, past run, or superseded open cannot switch chats.
        for (key, run, request) in [
            (worker_key.clone(), epoch, serial),
            (active_key.clone(), epoch.wrapping_sub(1), serial),
            (active_key.clone(), epoch, serial.wrapping_sub(1)),
        ] {
            let _ = update_remote(&mut app, Action::RemoteOpened(key, worker_key.clone(), target_profile.clone(), run, request, false, "g-worker".into(), worker_reply.clone()));
            assert_eq!(app.connections.stock_profile(), "default");
            assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        }
        // The profile list can change while groups.open is in flight.
        let worker = app.connections.stock_profiles.pop().unwrap();
        assert_eq!(worker.name, "worker");
        let _ = update_remote(&mut app, Action::RemoteOpened(active_key.clone(), worker_key.clone(), target_profile.clone(), epoch, serial, false, "g-worker".into(), worker_reply.clone()));
        assert_eq!(app.connections.stock_profile(), "default");
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        app.connections.stock_profiles.push(worker);
        let _ = update_remote(&mut app, Action::RemoteOpened(active_key, worker_key.clone(), target_profile, epoch, serial, false, "g-worker".into(), worker_reply));
        assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
        assert_eq!(app.connections.stock_profile(), "worker");
        assert_eq!(app.chat.connection().unwrap().route.profile(), Some("worker"));
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-worker"));
        assert_eq!(app.chat.roster_audience, Some(mercury_library::RosterAudience::Group { group_id: "g-worker".into() }));
        assert!(app.bots.roster, "roster stays open after switching profiles");

        // 4. Selecting default's "Team" from worker switches back to session-default on default.
        let active_key = app.chat.route_key().unwrap();
        let active_conn = app.chat.connection().unwrap();
        active_conn.connect().await.unwrap();
        let epoch = app.run_id;
        app.bots.remote_key = active_key.clone();
        let (back_conn, target_profile, close_after) = open_target(&app, &active_conn, false, Some("default")).unwrap();
        assert_eq!(target_profile.as_deref(), Some("default"));
        assert_eq!(back_conn.route.profile(), None);
        let back_reply = back_conn.request("groups.open", json!({"group_id": "g-default"})).await;
        if close_after { back_conn.close(); }
        app.bots.remote_open = app.bots.remote_open.wrapping_add(1);
        let serial = app.bots.remote_open;
        let _ = update_remote(&mut app, Action::RemoteOpened(active_key, default_key.clone(), target_profile, epoch, serial, false, "g-default".into(), back_reply));
        assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
        assert_eq!(app.connections.stock_profile(), "default");
        assert_eq!(app.chat.connection().unwrap().route.profile(), None);
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        assert_eq!(app.chat.roster_audience, Some(mercury_library::RosterAudience::Group { group_id: "g-default".into() }));

        // 5. A server refusal on a sibling row keeps the current chat and active profile unchanged.
        let active_key = app.chat.route_key().unwrap();
        let active_conn = app.chat.connection().unwrap();
        active_conn.connect().await.unwrap();
        let epoch = app.run_id;
        app.bots.remote_key = active_key.clone();
        let (denied_conn, target_profile, close_after) = open_target(&app, &active_conn, false, Some("worker")).unwrap();
        let denied_reply = denied_conn.request("groups.open", json!({"group_id": "g-denied"})).await;
        if close_after { denied_conn.close(); }
        assert!(denied_reply.is_err());
        app.bots.remote_open = app.bots.remote_open.wrapping_add(1);
        let serial = app.bots.remote_open;
        let _ = update_remote(&mut app, Action::RemoteOpened(active_key, worker_key.clone(), target_profile, epoch, serial, false, "g-denied".into(), denied_reply));
        assert!(app.bots.error.is_some(), "a refused sibling open surfaces an error");
        assert_eq!(app.connections.stock_profile(), "default");
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        assert_eq!(app.chat.roster_audience, Some(mercury_library::RosterAudience::Group { group_id: "g-default".into() }));

        // 6. An unserved sibling profile or a non-stock route is refused locally without moving the serial or chat.
        let serial = app.bots.remote_open;
        let _ = remote_open(&mut app, "g-ghost".into(), false, Some("ghost".into()));
        assert!(app.bots.error.is_some());
        assert_eq!(app.bots.remote_open, serial);
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        let non_stock = super::super::remote::Connection::new(root.clone(), route(None, false), app.config.clone());
        assert!(open_target(&app, &non_stock, false, Some("worker")).is_err());

        // 7. A running turn or pending draft upload blocks a late cross-profile open from switching.
        let worker_summary = roster_summary(&root, &worker_key, false, "g-worker", &json!({
            "session_id": "session-worker", "group": {"id": "g-worker", "name": "Team"}
        })).unwrap();
        app.running = true;
        app.open_remote_roster_on_profile("worker", worker_summary.clone());
        assert_eq!(app.connections.stock_profile(), "default");
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));
        app.running = false;
        app.draft_files.pending = 1;
        app.open_remote_roster_on_profile("worker", worker_summary.clone());
        assert_eq!(app.connections.stock_profile(), "default");
        app.draft_files.pending = 0;

        // 8. A scoped client falls back to groups.list and never sees sibling rows.
        *scoped.lock().unwrap() = true;
        app.connections.stock_profiles.clear();
        app.open_remote_roster_on_profile("worker", worker_summary);
        assert_eq!(app.connections.stock_profile(), "default");
        let scoped_listing = list_groups(app.chat.connection().unwrap()).await.unwrap();
        let active_key = app.chat.route_key().unwrap();
        let epoch = app.run_id;
        app.bots.remote_key = active_key.clone();
        app.bots.remote_revision = 9;
        let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(active_key, epoch, 9, Ok(scoped_listing)));
        assert_eq!(app.bots.remote_groups.len(), 1);
        assert_eq!(app.bots.remote_groups[0].id, "g-default");
        let serial = app.bots.remote_open;
        let _ = remote_open(&mut app, "g-worker".into(), false, Some("worker".into()));
        assert!(app.bots.error.is_some());
        assert_eq!(app.bots.remote_open, serial);
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-default"));

        assert_eq!(
            *opened_calls.lock().unwrap(),
            vec![
                (None, "g-default".into()),
                (Some("worker".into()), "g-worker".into()),
                (None, "g-default".into()),
                (Some("worker".into()), "g-denied".into()),
            ]
        );
        for (_, conn) in app.gateway_pool.drain() { conn.close(); }
        server.abort();
    }

    /// With identical group IDs on `default` and `worker`, opening `worker` scopes subsequent
    /// `groups.list` fallback, `groups.update` and `groups.delete` to `worker`, leaving `default`'s
    /// group unchanged.
    #[tokio::test]
    async fn opening_worker_keeps_subsequent_list_edit_and_delete_scoped_away_from_default() {
        use axum::{Json, Router, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        async fn submit(app: &mut Mercury, action: Action) {
            use iced::futures::StreamExt;
            let mut pending = vec![update_remote(app, action)];
            while let Some(task) = pending.pop() {
                let Some(mut stream) = iced_runtime::task::into_stream(task) else { continue };
                while let Some(event) = stream.next().await {
                    if let iced_runtime::Action::Output(Message::Bot(reply)) = event {
                        pending.push(update_remote(app, reply));
                    }
                }
            }
            assert!(!app.bots.remote_busy);
            assert!(app.bots.error.is_none(), "{:?}", app.bots.error);
        }

        let store = Arc::new(Mutex::new(BTreeMap::from([
            ("default".to_owned(), BTreeMap::from([("same-id".to_owned(), "Team".to_owned())])),
            ("worker".to_owned(), BTreeMap::from([("same-id".to_owned(), "Team".to_owned())])),
        ])));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket": "fixture"})) }))
            .route("/api/ws", get({
                let store = store.clone();
                move |ws: WebSocketUpgrade| {
                    let store = store.clone();
                    async move {
                        ws.protocols([PROTOCOL]).on_upgrade(move |mut socket| {
                            let store = store.clone();
                            async move {
                                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                                    let request: Value = serde_json::from_str(&text).unwrap();
                                    let method = request["method"].as_str().unwrap_or_default();
                                    let params = &request["params"];
                                    let target = params["profile"].as_str().unwrap_or("default").to_owned();
                                    let reply = match method {
                                        "bots.list" => json!({"jsonrpc":"2.0","id":request["id"],"result":{"bots":[]}}),
                                        "groups.list_all" => json!({"jsonrpc":"2.0","id":request["id"],
                                            "error":{"code":4403,"message":"refused","data":{"reason":"permission_denied"}}}),
                                        "groups.list" => {
                                            let groups: Vec<Value> = store.lock().unwrap().get(&target).into_iter().flatten()
                                                .map(|(id, name)| json!({"id":id,"name":name,"members":[
                                                    {"id":"a","display_name":"A"},{"id":"b","display_name":"B"}
                                                ]})).collect();
                                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"groups": groups}})
                                        }
                                        "groups.open" => {
                                            let id = params["group_id"].as_str().unwrap_or_default();
                                            let name = store.lock().unwrap().get(&target).and_then(|m| m.get(id)).cloned();
                                            match name {
                                                Some(name) => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                                    "session_id": format!("session-{target}"), "group": {"id": id, "name": name}}}),
                                                None => json!({"jsonrpc":"2.0","id":request["id"],
                                                    "error":{"code":4004,"message":"not found"}}),
                                            }
                                        }
                                        "groups.update" => {
                                            let id = params["group_id"].as_str().unwrap_or_default().to_owned();
                                            let name = params["name"].as_str().unwrap_or_default().to_owned();
                                            let mut guard = store.lock().unwrap();
                                            if let Some(slot) = guard.get_mut(&target).and_then(|m| m.get_mut(&id)) {
                                                *slot = name.clone();
                                                json!({"jsonrpc":"2.0","id":request["id"],"result":{"group":{"id":id,"name":name}}})
                                            } else {
                                                json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4004,"message":"not found"}})
                                            }
                                        }
                                        "groups.delete" => {
                                            let id = params["group_id"].as_str().unwrap_or_default();
                                            let removed = store.lock().unwrap().get_mut(&target).and_then(|m| m.remove(id));
                                            if removed.is_some() {
                                                json!({"jsonrpc":"2.0","id":request["id"],"result":{"ok":true}})
                                            } else {
                                                json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4004,"message":"not found"}})
                                            }
                                        }
                                        _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                                    };
                                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                                }
                            }
                        })
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (mut app, _boot) = Mercury::new();
        let dir = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(dir.path()).unwrap();
        let root = library.root().to_owned();
        app.library = Some(library);
        super::super::gateway_oauth::save_stock_fixture_login(&root, &origin);
        app.connections.config.mode = super::super::connections::Mode::Remote;
        app.connections.config.url = origin.clone();
        app.connections.stock_profiles = vec![
            super::super::remote::StockProfile { name: "default".into(), model: None },
            super::super::remote::StockProfile { name: "worker".into(), model: None },
        ];
        let default_route = super::super::remote::Route::remote(&root, &origin, "").unwrap();
        let default_key = default_route.view_key().unwrap();
        let default_conn = app.pooled_gateway(root.clone(), default_route);
        default_conn.connect().await.unwrap();
        app.chat.connection = Some(default_conn.clone());
        app.bots.roster = true;
        app.bots.remote_key = default_key.clone();
        app.run_id = 7;

        // 1. Open worker's `same-id` row from default.
        let (worker_open_conn, target_profile, close_after) = open_target(&app, &default_conn, false, Some("worker")).unwrap();
        let worker_key = worker_open_conn.route.view_key().unwrap();
        let open_reply = worker_open_conn.request("groups.open", json!({"group_id": "same-id"})).await;
        if close_after { worker_open_conn.close(); }
        app.bots.remote_open = 1;
        let _ = update_remote(&mut app, Action::RemoteOpened(default_key, worker_key, target_profile, 7, 1, false, "same-id".into(), open_reply));
        assert_eq!(app.connections.stock_profile(), "worker");
        assert_eq!(app.current.as_ref().map(|c| c.id.as_str()), Some("session-worker"));

        // 2. Fallback `groups.list` on the switched worker connection lists worker's row.
        let worker_conn = app.chat.connection().unwrap();
        let worker_key = app.chat.route_key().unwrap();
        let epoch = app.run_id;
        app.bots.remote_key = worker_key.clone();
        app.bots.remote_revision = 4;
        let listing = list_groups(worker_conn.clone()).await.unwrap();
        let _ = update_remote(&mut app, Action::RemoteGroupsLoaded(worker_key.clone(), epoch, 4, Ok(listing)));
        assert_eq!(app.bots.remote_groups.len(), 1);
        assert_eq!(app.bots.remote_groups[0].profile.as_deref(), Some("worker"));

        // 3. Edit worker's `same-id` over the actual socket; default's `same-id` stays untouched.
        let _ = update_remote(&mut app, Action::EditGroup("same-id".into(), Some("worker".into())));
        let _ = update_remote(&mut app, Action::GroupName("Worker Renamed".into()));
        submit(&mut app, Action::SaveGroup).await;
        assert_eq!(app.bots.remote_groups[0].name, "Worker Renamed");
        assert_eq!(store.lock().unwrap()["worker"]["same-id"], "Worker Renamed");
        assert_eq!(store.lock().unwrap()["default"]["same-id"], "Team", "default group must stay unchanged after worker edit");

        // 4. Delete worker's `same-id` over the actual socket; default's `same-id` stays untouched.
        let _ = update_remote(&mut app, Action::DeleteGroup("same-id".into(), Some("worker".into())));
        submit(&mut app, Action::ConfirmDelete).await;
        assert!(app.bots.remote_groups.is_empty());
        assert!(!store.lock().unwrap()["worker"].contains_key("same-id"));
        assert_eq!(store.lock().unwrap()["default"]["same-id"], "Team", "default group must stay unchanged after worker delete");

        for (_, conn) in app.gateway_pool.drain() { conn.close(); }
        server.abort();
    }
}
