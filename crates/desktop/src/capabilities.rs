//! Capabilities page: port of app/capabilities (Skills · Plugins · Connectors · Tools).
//! The skills catalog is the published snapshot (`docs/api/skills.json`, ~104k rows),
//! decoded off the UI thread on first open. Installing, removing and switching a skill
//! writes the profile's skill library, which the agent reads on its next tool call.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use mercury_engine::{connector, skill_catalog::{self, Entry}, tools, settings::ProfileSettings};
use iced::{Alignment, Border, Color, ContentFit, Element, Fill, Length, Task,
    widget::{Space, button, column, container, image, pick_list, row, rule, stack, text_input, toggler}};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::LazyLock};

mod review;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Page { #[default] Skills, Plugins, Connectors, Toolsets }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Sort { #[default] Featured, Name, Installed }
impl std::fmt::Display for Sort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self { Sort::Featured => tr("Featured"), Sort::Name => tr("Alphabetical"), Sort::Installed => tr("Installed first") })
    }
}

#[derive(Clone)]
pub(super) enum Action {
    Show(Page), Search(String), Loaded(Result<usize, String>),
    Source(Facet), Category(Facet), InstalledOnly(bool), SortBy(Sort), ClearFilters, More,
    Hero(isize), Open(String), CloseDetail, Install(String), Installed(String, Result<skill_catalog::Status, String>),
    Enable(String, bool), Remove(String), EnableAll(bool),
    PluginCategory(Facet), Toolset(&'static str, bool),
    #[cfg(feature = "warlock")]
    WarlockEnable(bool),
    #[cfg(feature = "warlock")]
    WarlockUseMcp(bool),
    #[cfg(feature = "warlock")]
    WarlockBundle(String),
    #[cfg(feature = "warlock")]
    WarlockSaveBundle,
    #[cfg(feature = "warlock")]
    WarlockManual,
    /// Open the review of a catalog row before installing or updating it.
    PluginReview(String), PluginReviewCancel, PluginCheckCompatibility,
    PluginCompatibilityChecked(uuid::Uuid, Result<std::sync::Arc<mercury_engine::plugins::ReviewedCatalogPlugin>, String>),
    PluginConfirm(uuid::Uuid),
    PluginInstalled(String, Result<String, String>), PluginEnable(String, bool), PluginRemove(String), PluginsInstalledOnly(bool),
    PluginsCheck, PluginsChecked(Result<mercury_engine::plugins::updates::Status, String>),
    LaunchPluginsChecked(Result<mercury_engine::plugins::updates::Status, String>),
    PluginOpen(String), PluginClose, PluginField(String, String), PluginClearSecret(String), PluginSaveConfig, PluginSignIn(String), PluginSignedIn(String, Result<usize, String>),
    DiscoverSkills, SkillsReady(u64, Result<Value, String>), RuntimePlugins(Result<Value,String>),
    Url(String), Token(String), Save(bool), DiscoverTools, ToolsReady(u64, Result<Vec<String>, String>),
    Review(review::Action),
}

/// A filter value shown in a pick list; `None` is the "All …" row.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Facet { pub value: Option<String>, label: String, count: Option<usize> }
impl std::fmt::Display for Facet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr(&self.label))?;
        if let Some(count) = self.count { write!(f, " · {count}")?; }
        Ok(())
    }
}
fn all(label: &str) -> Facet { Facet { value: None, label: label.into(), count: None } }
fn facet(value: &str, count: usize) -> Facet { Facet { value: Some(value.into()), label: value.into(), count: Some(count) } }

const PAGE: usize = 60;
const SHELF: usize = 6;

#[derive(Default)]
pub(super) struct State {
    page: Page, search: String, loaded: bool, loading: bool, error: Option<String>, notice: Option<String>,
    source: Option<String>, category: Option<String>, installed_only: bool, sort: Sort, limit: usize, hero: usize,
    status: skill_catalog::Status, installing: BTreeSet<String>, detail: Option<String>, document: Option<String>,
    sources: Vec<Facet>, categories: Vec<Facet>, plugin_category: Option<String>,
    plugins_installed: Vec<mercury_engine::plugins::Installed>, plugin_catalog: Vec<Plugin>, plugin_updates: mercury_engine::plugins::updates::Status, plugin_checking: bool, plugin_busy: BTreeSet<String>, plugins_installed_only: bool, plugin_pages: Vec<super::plugin_pages::Page>,
    plugin_detail: Option<String>,
    plugin_review: Option<PluginReview>,
    plugin_form: std::collections::BTreeMap<String, String>, plugin_clear_secrets: BTreeSet<String>, gateway_plugins: Vec<Value>,
    review: review::State,
    #[cfg(feature = "warlock")]
    warlock_bundle: String,
    #[cfg(feature = "warlock")]
    warlock_manual: bool,
    local: Vec<Value>, url: String, saved_url: String, token: String, has_token: bool, environment: bool, tools: Vec<String>, busy: bool, revision: u64,
}

// ---------------------------------------------------------------- plugins snapshot
/// A catalog row: the bundled catalog, or the newer one fetched at launch or by the daily update.
type Plugin = mercury_engine::plugins::updates::Row;

// ---------------------------------------------------------------- artwork
const ART_ONE: &[u8] = include_bytes!("../assets/catalog/official-art-card-one.jpg");
const ART_FEATURE: &[u8] = include_bytes!("../assets/catalog/official-art-feature.jpg");
const ART_MAIN: &[u8] = include_bytes!("../assets/catalog/official-art.jpg");
const ART_TWO: &[u8] = include_bytes!("../assets/catalog/official-art-card-two.jpg");
/// `catalog-curation.json` artwork, keyed by `category/name` of the built-in skill.
fn artwork(entry: &Entry) -> Option<image::Handle> {
    // Pre-cropped to the banner's aspect: the renderer does not clip an
    // overflowing `ContentFit::Cover` image to its container.
    static HANDLES: LazyLock<[image::Handle; 4]> = LazyLock::new(|| [ART_ONE, ART_FEATURE, ART_MAIN, ART_TWO].map(|bytes| crop(bytes, HERO_ASPECT)));
    let key = entry.id.strip_prefix("NousResearch/hermes-agent/skills/")?;
    Some(HANDLES[match key {
        "autonomous-ai-agents/hermes-agent" => 0, "autonomous-ai-agents/computer-use" => 1,
        "autonomous-ai-agents/codex" => 2, "autonomous-ai-agents/claude-code" => 3, _ => return None,
    }].clone())
}

const HERO_ASPECT: f32 = 3.6;
fn crop(bytes: &'static [u8], aspect: f32) -> image::Handle {
    let Ok(decoded) = ::image::load_from_memory(bytes) else { return image::Handle::from_bytes(bytes) };
    let (w, h) = (decoded.width(), decoded.height());
    // Bundled catalog art is stored pre-cropped to the banner aspect; other art is centre-cropped here.
    if (w as f32 / aspect) as u32 == h { return image::Handle::from_rgba(w, h, decoded.into_rgba8().into_raw()) }
    let (cw, ch) = if w as f32 / h as f32 > aspect { ((h as f32 * aspect) as u32, h) } else { (w, (w as f32 / aspect) as u32) };
    let rgba = decoded.crop_imm((w - cw) / 2, (h - ch) / 2, cw, ch).to_rgba8();
    image::Handle::from_rgba(cw, ch, rgba.into_raw())
}

// ---------------------------------------------------------------- update
pub(super) fn open(app: &mut Mercury) -> Task<Message> {
    let root = app.library.as_ref().map(|lib| lib.root().to_owned());
    let state = &mut app.capabilities;
    state.detail = None; state.document = None; state.error = None; state.token.clear(); state.limit = PAGE;
    #[cfg(feature = "warlock")]
    {
        state.warlock_bundle = app.profile_settings.saved.warlock.as_ref()
            .and_then(|config| config.bundle.as_ref()).map(|path| path.display().to_string()).unwrap_or_default();
        state.warlock_manual = false;
    }
    if let Some(root) = &root {
        match skill_catalog::status(root) { Ok(status) => state.status = status, Err(e) => state.error = Some(crate::tr_format!("Could not read installed skills: {e:#}", "无法读取已安装的技能。{e:#}", "無法讀取已安裝的技能。{e:#}")) }
        match connector::summary(root) {
            Ok(info) => { state.has_token = info.has_token; state.environment = info.environment; state.saved_url.clone_from(&info.url); state.url = info.url; }
            Err(e) => state.error = Some(e.to_string()),
        }
    }
    let page = state.page;
    let mut tasks = vec![update(app, Action::Show(page))];
    if !app.capabilities.loaded && !app.capabilities.loading {
        app.capabilities.loading = true;
        tasks.push(Task::perform(async { tokio::task::spawn_blocking(|| skill_catalog::entries().len()).await.map_err(|e| e.to_string()) },
            |r| Message::Capability(Action::Loaded(r))));
    }
    Task::batch(tasks)
}

pub(super) fn open_skills(app: &mut Mercury) -> Task<Message> {
    app.capabilities.page = Page::Skills;
    app.update(Message::Navigate(super::Screen::Tools))
}

impl State {
    /// Plugin pages of the enabled plugins: each adds a destination to the global rail.
    pub(super) fn plugin_pages(&self) -> &[super::plugin_pages::Page] { &self.plugin_pages }
}

fn load_plugins(state: &mut State, root: &std::path::Path) {
    state.plugins_installed = mercury_engine::plugins::installed(root).unwrap_or_default();
    state.plugin_catalog = mercury_engine::plugins::updates::catalog(root);
    state.plugin_updates = mercury_engine::plugins::updates::status(root);
    state.plugin_pages = super::plugin_pages::discover(root, &state.plugins_installed);
}

/// Refresh the plugin catalog and apply plugin updates when the app starts. The gateway does the
/// same when it starts, but it may still be running from an earlier launch.
pub(super) fn at_launch(app: &Mercury) -> Task<Message> {
    let Some(profile) = app.library.clone() else { return Task::none() };
    if !app.profile_settings.saved.plugin_auto_update { return Task::none(); }
    Task::perform(async move { mercury_engine::plugins::updates::run(profile).await.map_err(|e| format!("{e:#}")) },
        |result| pressed(Action::LaunchPluginsChecked(result)))
}

fn reset_paging(state: &mut State) { state.limit = PAGE; state.detail = None; state.document = None; state.review.close(); }

fn refresh_runtime_plugins(app:&mut Mercury)->Task<Message>{
    let Ok(conn)=app.chat_connection() else{return Task::none()};
    Task::perform(async move{conn.request("commands.catalog",json!({})).await},|result|Message::Capability(Action::RuntimePlugins(result)))
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let status_conn = if matches!(&action,Action::Show(Page::Plugins)){app.chat_connection().ok()}else{None};
    let root = app.library.as_ref().map(|lib| lib.root().to_owned());
    let review_root = root.as_deref().filter(|_| review::local_root(app).is_some());
    let workspace = matches!(action, Action::DiscoverSkills).then(|| app.workspace()).flatten();
    let state = &mut app.capabilities;
    match action {
        Action::Show(page) => {
            state.revision = state.revision.wrapping_add(1); state.busy = false; state.page = page; state.error = None; state.notice = None;
            reset_paging(state);
            if page == Page::Skills { review::refresh(state, review_root); return update(app, Action::DiscoverSkills); }
            if page == Page::Plugins {
                if let Some(root) = &root { load_plugins(state, root); }
                if let Some(conn)=status_conn {return Task::perform(async move{conn.request("commands.catalog",json!({})).await},|r|Message::Capability(Action::RuntimePlugins(r)));}
            }
        }
        Action::RuntimePlugins(result)=>match result{Ok(value)=>{state.gateway_plugins=value["plugin_status"].as_array().cloned().unwrap_or_default();return super::slash::refresh(app);},Err(error)=>state.error=Some(crate::tr_format!("Could not refresh plugin status: {error}", "无法刷新插件状态。{error}", "無法重新整理外掛程式狀態。{error}"))},
        Action::Search(s) => { state.search = s; reset_paging(state); }
        Action::Loaded(result) => {
            state.loading = false;
            match result {
                Ok(_) => {
                    state.loaded = true;
                    let mut sources = std::collections::BTreeMap::<&str, usize>::new();
                    let mut categories = std::collections::BTreeMap::<&str, usize>::new();
                    for e in skill_catalog::entries() { *sources.entry(&e.source).or_default() += 1; *categories.entry(&e.category).or_default() += 1; }
                    let mut sources: Vec<_> = sources.into_iter().collect(); sources.sort_by(|a, b| b.1.cmp(&a.1));
                    let mut categories: Vec<_> = categories.into_iter().collect(); categories.sort_by(|a, b| b.1.cmp(&a.1));
                    let official = sources.iter().filter(|(s, _)| skill_catalog::is_official(s)).map(|(_, n)| n).sum();
                    state.sources = std::iter::once(all("All sources")).chain(std::iter::once(facet("Official", official)))
                        .chain(sources.iter().map(|(s, n)| facet(s, *n))).collect();
                    state.categories = std::iter::once(all("All categories")).chain(categories.iter().map(|(c, n)| facet(c, *n))).collect();
                }
                Err(e) => state.error = Some(crate::tr_format!("Could not load the skills catalog: {e}", "无法加载技能目录。{e}", "無法載入技能目錄。{e}")),
            }
        }
        Action::Source(f) => { state.source = f.value; reset_paging(state); }
        Action::Category(f) => { state.category = f.value; reset_paging(state); }
        Action::InstalledOnly(on) => { state.installed_only = on; reset_paging(state); }
        Action::SortBy(sort) => { state.sort = sort; reset_paging(state); }
        Action::ClearFilters => { state.source = None; state.category = None; state.installed_only = false; state.search.clear(); state.sort = Sort::Featured; reset_paging(state); }
        Action::More => state.limit += PAGE,
        Action::Hero(step) => {
            let n = featured().len().max(1) as isize;
            state.hero = (((state.hero as isize + step) % n + n) % n) as usize;
        }
        Action::Open(id) => {
            state.document = root.as_ref().and_then(|root| skill_catalog::document(root, &id).ok().flatten());
            state.detail = Some(id);
        }
        Action::CloseDetail => { state.detail = None; state.document = None; }
        Action::Install(id) => {
            let Some(root) = root else { return Task::none() };
            if !state.installing.insert(id.clone()) { return Task::none(); }
            state.notice = None; state.error = None;
            let key = id.clone();
            return Task::perform(async move { skill_catalog::install(&root, &key).await.map_err(|e| format!("{e:#}")) },
                move |r| Message::Capability(Action::Installed(id.clone(), r)));
        }
        Action::Installed(id, result) => {
            state.installing.remove(&id);
            let name = id.rsplit('/').next().unwrap_or(&id).to_owned();
            match result {
                Ok(status) => { state.status = status; state.notice = Some(crate::tr_format!("Installed {name}. Mercury can use it in your next message.", "已安装 {name}。Mercury 可在下一条消息中使用它。", "已安裝 {name}。Mercury 可在下一則訊息中使用它。"));
                    if state.detail.as_deref() == Some(id.as_str()) { state.document = root.as_ref().and_then(|r| skill_catalog::document(r, &id).ok().flatten()); } }
                Err(e) => state.error = Some(crate::tr_format!("Could not install {name}: {e}", "无法安装 {name}。{e}", "無法安裝 {name}。{e}")),
            }
        }
        Action::Enable(id, on) => {
            let Some(root) = root else { return Task::none() };
            match skill_catalog::enable(&root, &id, on) { Ok(status) => state.status = status, Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::EnableAll(on) => {
            let Some(root) = root else { return Task::none() };
            let ids: Vec<String> = state.status.installed.iter().filter(|id| state.status.disabled.contains(*id) == on).cloned().collect();
            for id in ids { match skill_catalog::enable(&root, &id, on) { Ok(status) => state.status = status, Err(e) => { state.error = Some(format!("{e:#}")); break; } } }
        }
        Action::Remove(id) => {
            let Some(root) = root else { return Task::none() };
            match skill_catalog::remove(&root, &id) { Ok(status) => { state.status = status; state.document = None; } Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::PluginCategory(f) => { state.plugin_category = f.value; state.limit = PAGE; }
        Action::PluginsInstalledOnly(on) => { state.plugins_installed_only = on; state.limit = PAGE; }
        Action::PluginOpen(name) => if let Some(root) = &root {
            let values = mercury_engine::plugins::config(root, &name);
            state.plugin_form = mercury_engine::plugins::config_schema(root, &name).into_iter()
                .map(|f| {
                    let v = if f.secret {
                        String::new()
                    } else {
                        values.get(&f.key).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or(f.default)
                    };
                    (f.key, v)
                }).collect();
            state.plugin_clear_secrets.clear();
            state.plugin_detail = Some(name); state.error = None; state.notice = None;
        },
        Action::PluginClose => { state.plugin_detail = None; state.plugin_form.clear(); state.plugin_clear_secrets.clear(); }
        Action::PluginField(key, value) => {
            if !value.trim().is_empty() { state.plugin_clear_secrets.remove(&key); }
            state.plugin_form.insert(key, value);
        }
        Action::PluginClearSecret(key) => {
            if !state.plugin_clear_secrets.remove(&key) {
                state.plugin_clear_secrets.insert(key.clone());
                state.plugin_form.insert(key, String::new());
            }
        }
        Action::PluginSaveConfig => if let (Some(library), Some(name)) = (app.library.as_ref(), &state.plugin_detail) {
            match library.save_plugin_config_form(name, &state.plugin_form, &state.plugin_clear_secrets) {
                Ok(()) => {
                    for field in mercury_engine::plugins::config_schema(library.root(), name).into_iter().filter(|f| f.secret) {
                        state.plugin_form.insert(field.key, String::new());
                    }
                    state.plugin_clear_secrets.clear();
                    state.error = None;
                    state.notice = Some(tr("Plugin settings saved. They apply from the next message.").into());
                    return refresh_runtime_plugins(app);
                }
                Err(e) => { state.notice = None; state.error = Some(format!("{e:#}")); }
            }
        },
        Action::PluginSignIn(name) => {
            let Some(profile) = app.library.clone() else { return Task::none() };
            if !state.plugin_busy.insert(name.clone()) { return Task::none(); }
            state.notice = Some(tr("Finish signing in in your browser…").into()); state.error = None;
            let target = name.clone();
            return Task::perform(async move {
                mercury_engine::plugins::sign_in(&profile, &target, |url: &str| { let _ = super::open_url(url); }).await.map_err(|e| format!("{e:#}"))
            }, move |r| pressed(Action::PluginSignedIn(name.clone(), r)));
        }
        Action::PluginSignedIn(name, result) => {
            state.plugin_busy.remove(&name);
            match result { Ok(n) => { state.notice = Some(crate::tr_format!("Signed in to {n} server{}.", "已登录 {n} 台服务器{}。", "已登入 {n} 臺伺服器{}。", crate::i18n::plural(n))); state.error = None; } Err(e) => { state.notice = None; state.error = Some(e); } }
        }
        Action::PluginReview(name) => {
            let Some(plugin) = state.plugin_catalog.iter().find(|p| p.name == name) else { return Task::none() };
            state.plugin_review = Some(PluginReview::new(plugin.clone()));
            state.error = None;
        }
        Action::PluginReviewCancel => state.plugin_review = None,
        Action::PluginCheckCompatibility => {
            let (Some(profile), Some(review)) = (app.library.clone(), state.plugin_review.as_mut()) else { return Task::none() };
            if matches!(review.check, Compatibility::Checking | Compatibility::Checked(Ok(_))) {
                return Task::none();
            }
            review.check = Compatibility::Checking;
            let id = review.id;
            let entry = review.plugin.entry.clone();
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || mercury_engine::plugins::review_catalog_plugin(&profile, &entry)
                    .map(std::sync::Arc::new).map_err(|error| format!("{error:#}")))
                    .await.unwrap_or_else(|error| Err(error.to_string()))
            }, move |result| pressed(Action::PluginCompatibilityChecked(id, result)));
        }
        Action::PluginCompatibilityChecked(id, result) => {
            if let Some(review) = state.plugin_review.as_mut().filter(|review| review.id == id)
                && matches!(review.check, Compatibility::Checking)
            {
                review.check = Compatibility::Checked(result);
            }
        }
        Action::PluginConfirm(id) => {
            let (Some(profile), Some(review)) = (app.library.clone(), state.plugin_review.as_ref().filter(|review| review.id == id))
                else { return Task::none() };
            let name = review.plugin.name.clone();
            if state.plugin_busy.contains(&name) { return Task::none(); }
            // A refresh can change the source, revision or disclosure of the reviewed item.
            state.plugin_catalog = mercury_engine::plugins::updates::catalog(profile.root());
            let plugin = match recheck(&state.plugin_catalog, &review.plugin) {
                Recheck::Reviewed(plugin) => plugin,
                Recheck::Moved(plugin) => {
                    state.plugin_review = Some(PluginReview::new(plugin.clone()));
                    state.error = None;
                    state.notice = Some(crate::tr_format!("The catalog changed {} while you were reviewing it. Review the current entry before installing.", "审阅期间，目录中的 {} 已更改。请在安装前查看最新内容。", "審閱期間，目錄中的 {} 已更改。請在安裝前查看最新內容。", display(plugin)));
                    return Task::none();
                }
                Recheck::Withdrawn => {
                    state.plugin_review = None;
                    state.notice = None;
                    state.error = Some(crate::tr_format!("{name} is no longer offered by the plugin catalog, so nothing was installed.", "插件目录已不再提供 {name}，未安装任何内容。", "外掛程式目錄已不再提供 {name}，未安裝任何內容。"));
                    return Task::none();
                }
            };
            let Compatibility::Checked(Ok(prepared)) = &review.check else { return Task::none() };
            let prepared = prepared.clone();
            state.plugin_review = None;
            state.plugin_busy.insert(name.clone());
            state.error = None; state.notice = Some(crate::tr_format!("Installing {}…", "正在安装 {}…", "正在安裝 {}…", display(plugin)));
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || prepared.install(&profile).map(|p| install_notice(&p))
                    .map_err(|e| format!("{e:#}"))).await.unwrap_or_else(|e| Err(e.to_string()))
            }, move |result| pressed(Action::PluginInstalled(name.clone(), result)));
        }
        Action::PluginInstalled(name, result) => {
            state.plugin_busy.remove(&name);
            let succeeded=result.is_ok();
            match result { Ok(note) => { state.notice = Some(note); state.error = None; } Err(e) => { state.notice = None; state.error = Some(e); } }
            if let Some(root) = &root { load_plugins(state, root); }
            if succeeded{return refresh_runtime_plugins(app);}
        }
        Action::PluginsCheck => {
            let Some(profile) = app.library.clone() else { return Task::none() };
            if state.plugin_checking { return Task::none(); }
            state.plugin_checking = true; state.error = None; state.notice = Some(tr("Checking for plugin updates…").into());
            return Task::perform(async move { mercury_engine::plugins::updates::run(profile).await.map_err(|e| format!("{e:#}")) },
                |result| pressed(Action::PluginsChecked(result)));
        }
        Action::PluginsChecked(result) => {
            state.plugin_checking = false;
            match result {
                Ok(status) => {
                    state.notice = Some(mercury_engine::plugins::updates::summary(&status.outcomes).unwrap_or_else(|| tr("Every installed plugin is up to date.").into()));
                    let updated = status.outcomes.iter().any(|o| matches!(o, mercury_engine::plugins::updates::Outcome::Updated { .. }));
                    if let Some(root) = &root { load_plugins(state, root); }
                    if updated { return refresh_runtime_plugins(app); }
                }
                Err(e) => { state.notice = None; state.error = Some(e); }
            }
        }
        // A launch refresh speaks only when something changed; a failed fetch keeps the cached catalog.
        Action::LaunchPluginsChecked(result) => {
            let Ok(status) = result else { return Task::none() };
            if let Some(root) = &root { load_plugins(state, root); }
            if let Some(line) = mercury_engine::plugins::updates::summary(&status.outcomes) { app.note(line); }
            if status.outcomes.iter().any(|o| matches!(o, mercury_engine::plugins::updates::Outcome::Updated { .. })) {
                return refresh_runtime_plugins(app);
            }
        }
        Action::PluginEnable(name, on) => if let Some(profile) = &app.library {
            if let Err(e) = mercury_engine::plugins::set_enabled(profile, &name, on) { state.error = Some(format!("{e:#}")); }
            load_plugins(state, profile.root());
            return refresh_runtime_plugins(app);
        },
        Action::PluginRemove(name) => {
            let Some(profile) = app.library.clone() else { return Task::none() };
            if !state.plugin_busy.insert(name.clone()) { return Task::none(); }
            state.error = None; state.notice = Some(tr("Removing the plugin…").into());
            let removed = name.clone();
            // Windows may have to wait for the plugin to stop.
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || mercury_engine::plugins::uninstall(&profile, &removed).map(|()| tr("Plugin removed.").to_owned()).map_err(|e| format!("{e:#}"))).await.unwrap_or_else(|e| Err(e.to_string()))
            }, move |result| pressed(Action::PluginInstalled(name.clone(), result)));
        }
        #[cfg(feature = "warlock")]
        Action::WarlockBundle(value) => state.warlock_bundle = value,
        #[cfg(feature = "warlock")]
        Action::WarlockManual => state.warlock_manual = !state.warlock_manual,
        #[cfg(feature = "warlock")]
        Action::WarlockEnable(_) | Action::WarlockUseMcp(_) | Action::WarlockSaveBundle => {
            let Some(profile) = &app.library else { return Task::none() };
            let update = ProfileSettings::update_warlock(profile, |warlock| match action {
                Action::WarlockEnable(enabled) => warlock.enabled = enabled,
                Action::WarlockUseMcp(use_mcp) => warlock.use_mcp = use_mcp,
                Action::WarlockSaveBundle => {
                    let path = state.warlock_bundle.trim();
                    warlock.bundle = (!path.is_empty()).then(|| std::path::PathBuf::from(path));
                }
                _ => unreachable!("Warlock settings control"),
            });
            match update {
                Ok(saved) => app.profile_settings.saved = saved,
                Err(error) => state.error = Some(error.to_string()),
            }
        }
        Action::Toolset(key, on) => {
            let Some(profile) = &app.library else { return Task::none() };
            let mut changes = serde_json::Map::new(); changes.insert(key.into(), json!(on));
            match ProfileSettings::update(profile, &changes) { Ok(saved) => app.profile_settings.saved = saved, Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::DiscoverSkills => {
            let Some(path) = workspace else { state.local.clear(); return Task::none() };
            state.revision = state.revision.wrapping_add(1); let rev = state.revision;
            return Task::perform(async move { tokio::task::spawn_blocking(move || {
                let ctx = tools::Context::new(path)?; tools::invoke("skills_list", &json!({}), &ctx)
            }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string()) }, move |r| Message::Capability(Action::SkillsReady(rev, r)));
        }
        Action::SkillsReady(rev, result) if rev == state.revision => {
            if let Ok(value) = result { state.local = value["skills"].as_array().cloned().unwrap_or_default(); }
        }
        Action::Url(s) => { state.url = s; state.tools.clear(); state.revision = state.revision.wrapping_add(1); state.busy = false; }
        Action::Token(s) => { state.tools.clear(); state.token = s; state.revision = state.revision.wrapping_add(1); state.busy = false; }
        Action::Save(clear) => {
            let Some(profile) = &app.library else { return Task::none() };
            let url = if clear { "" } else { &state.url };
            match profile.with_profile_write(|root| connector::save(root, url, &state.token, clear)) {
                Ok(info) => { state.saved_url.clone_from(&info.url); state.url = info.url; state.token.clear(); state.environment = info.environment; state.has_token = info.has_token; state.tools.clear(); state.error = None;
                    state.notice = Some(if clear { tr("Disconnected the MCP server.").into() } else { tr("MCP server settings saved.").into() }); }
                Err(e) => state.error = Some(e.to_string()),
            }
            state.revision = state.revision.wrapping_add(1); state.busy = false;
        }
        Action::DiscoverTools => {
            if !can_discover(state) { return Task::none(); }
            let Some(root) = root else { return Task::none() };
            state.revision = state.revision.wrapping_add(1); let rev = state.revision; state.busy = true; state.error = None;
            return Task::perform(async move { connector::discover(&root).await.map_err(|e| e.to_string()) }, move |r| Message::Capability(Action::ToolsReady(rev, r)));
        }
        Action::Review(action) if app.screen == super::Screen::Tools && state.page == Page::Skills && state.detail.is_none() =>
            return review::update(state, review_root, action),
        Action::ToolsReady(rev, r) if rev == state.revision => { state.busy = false; match r { Ok(tools) => state.tools = tools, Err(e) => state.error = Some(e) } }
        _ => {}
    }
    Task::none()
}

// ---------------------------------------------------------------- queries
fn featured() -> Vec<&'static Entry> {
    let mut picks: Vec<_> = skill_catalog::entries().iter().filter(|e| e.featured > 0).collect();
    picks.sort_by_key(|e| e.featured); picks
}
fn installed(state: &State, e: &Entry) -> bool { state.status.installed.contains(&e.id) }
fn enabled(state: &State, e: &Entry) -> bool { installed(state, e) && !state.status.disabled.contains(&e.id) }
fn source_label(source: &str) -> &str { match source { "built-in" => tr("Built-in"), "optional" => tr("Official"), other => other } }

/// Discover view = no search, no facet. Anything else is a flat filtered grid.
fn narrowed(state: &State) -> bool {
    !state.search.trim().is_empty() || state.source.is_some() || state.category.is_some() || state.installed_only || state.sort != Sort::Featured
}
fn filtered(state: &State) -> Vec<&'static Entry> {
    let terms: Vec<String> = state.search.to_lowercase().split_whitespace().map(str::to_owned).collect();
    let mut rows: Vec<&Entry> = skill_catalog::entries().iter().filter(|e| {
        (match state.source.as_deref() { None => true, Some("Official") => skill_catalog::is_official(&e.source), Some(s) => e.source == s })
            && state.category.as_deref().is_none_or(|c| e.category == c)
            && (!state.installed_only || installed(state, e))
            && terms.iter().all(|t| e.name.to_lowercase().contains(t) || e.description.to_lowercase().contains(t) || e.category.to_lowercase().contains(t) || e.author.to_lowercase().contains(t))
    }).collect();
    let rank = |e: &Entry| (e.featured == 0, !skill_catalog::is_official(&e.source));
    match state.sort {
        Sort::Featured => rows.sort_by_key(|e| rank(e)),
        Sort::Name => rows.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        Sort::Installed => rows.sort_by_key(|e| (!installed(state, e), rank(e))),
    }
    rows
}

// ---------------------------------------------------------------- view
fn pressed(action: Action) -> Message { Message::Capability(action) }

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let skills_count = state.status.installed.len();
    // The Tools page lists toolsets, so its badge counts the toolsets that are switched on.
    let saved = serde_json::to_value(&app.profile_settings.saved).unwrap_or_default();
    let tools_count = TOOLSETS.iter().filter(|(key, _, _)| saved[*key].as_bool().unwrap_or(false)).count();
    let pages = [(Page::Skills, tr("Skills"), Some(skills_count)), (Page::Plugins, tr("Plugins"), None), (Page::Connectors, tr("Connectors"), None), (Page::Toolsets, tr("Tools"), Some(tools_count))];
    let mut tabs = row![].spacing(4).align_y(Alignment::Center);
    for (page, name, meta) in pages {
        let active = state.page == page;
        let mut label = row![text(name).size(13).font(ui::medium()).color(if active { p.foreground } else { p.muted })].spacing(6).align_y(Alignment::Center);
        if let Some(n) = meta { label = label.push(text(n.to_string()).size(11).color(p.muted)); }
        tabs = tabs.push(button(label).padding([5, 11]).on_press(pressed(Action::Show(page)))
            .style(move |_, status| button::Style { background: (active || status == button::Status::Hovered).then_some(p.ink(if active { 0.09 } else { 0.05 }).into()),
                text_color: p.foreground, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }));
    }
    // PageHeader: the H1 in the display face, then the tab bar under it.
    // The portal's PageTabs: equal-width tabs over a hairline, the brand underline on the open one.
    let tabs: Element<'_, Message> = if app.artwork.is_some() {
        super::portal_shell::page_tabs(pages.iter().map(|(page, name, meta)| (*name, meta.map(|n| n.to_string()), Some(pressed(Action::Show(*page))), state.page == *page)).collect(), app.dark)
    } else { tabs.into() };
    let mut body = column![text(tr("Capabilities")).size(40).font(crate::appearance::DISPLAY_FONT).line_height(1.1), tabs].spacing(20);
    if let Some(err) = &state.error { body = body.push(banner(err, p.accent, p)); }
    if let Some(note) = &state.notice { body = body.push(banner(note, p.muted, p)); }
    body = body.push(match state.page {
        Page::Skills => skills(app),
        Page::Plugins => plugins(app),
        Page::Connectors => connectors(app),
        Page::Toolsets => toolsets(app),
    });
    super::settings::quiet_scroll(container(body).width(Fill).max_width(1080).padding(iced::Padding { top: 60.0, right: 36.0, bottom: 32.0, left: 36.0 })).height(Fill).into()
}

fn banner<'a>(message: &'a str, accent: Color, p: ui::Palette) -> Element<'a, Message> {
    container(text(message).size(12).color(p.foreground)).padding([8, 12]).width(Fill)
        .style(move |_| ui::panel(Color { a: 0.07, ..accent }, 6.0, Some(Color { a: 0.25, ..accent }))).into()
}

fn search_bar<'a>(placeholder: &'a str, value: &'a str, p: ui::Palette, trailing: Element<'a, Message>) -> Element<'a, Message> {
    container(row![ui::icon("search", 14, p.muted),
        text_input(placeholder, value).on_input(|s| pressed(Action::Search(s))).size(14).padding([6, 0])
            .style(move |_, _| text_input::Style { background: Color::TRANSPARENT.into(), border: Border::default(), icon: p.muted, placeholder: p.muted, value: p.foreground, selection: Color { a: 0.25, ..p.accent } }),
        trailing].spacing(8).align_y(Alignment::Center))
        .padding([4, 12]).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))).into()
}

fn skills(app: &Mercury) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    if let Some(id) = &state.detail { return detail(app, id); }
    if review::is_open(app) { return review::detail(app); }
    let all_on = !state.status.installed.is_empty() && state.status.disabled.is_empty();
    let bulk = row![text(tr("All")).size(12).color(p.muted), toggler(all_on).size(15).on_toggle(|on| pressed(Action::EnableAll(on)))].spacing(6).align_y(Alignment::Center);
    let mut col = column![search_bar(tr("Search skills…"), &state.search, p, bulk.into())].spacing(14);
    if let Some(shelf) = review::shelf(app) { col = col.push(shelf); }
    if !state.loaded {
        return col.push(container(text(if state.loading { tr("Loading the skills catalog…") } else { tr("The skills catalog is unavailable.") }).size(13).color(p.muted)).padding(30).center_x(Fill)).into();
    }
    let sort_options = [Sort::Featured, Sort::Name, Sort::Installed];
    let selected_source = state.sources.iter().find(|f| f.value.as_deref() == state.source.as_deref() || (f.value.is_none() && state.source.is_none())).cloned();
    let selected_category = state.categories.iter().find(|f| f.value == state.category).cloned();
    let filters = row![
        pick_list(state.sources.clone(), selected_source, |f| pressed(Action::Source(f))).text_size(12).padding([5, 9]),
        pick_list(state.categories.clone(), selected_category, |f| pressed(Action::Category(f))).text_size(12).padding([5, 9]),
        row![toggler(state.installed_only).size(15).on_toggle(|on| pressed(Action::InstalledOnly(on))), text(tr("Installed")).size(12)].spacing(6).align_y(Alignment::Center),
        Space::new().width(Fill),
        pick_list(sort_options, Some(state.sort), |s| pressed(Action::SortBy(s))).text_size(12).padding([5, 9]),
    ].spacing(10).align_y(Alignment::Center);
    col = col.push(filters);
    if narrowed(state) {
        let rows = filtered(state);
        if rows.is_empty() {
            return col.push(column![text(tr("No skills match")).size(15), text(tr("Try another search or clear the filters.")).size(12).color(p.muted),
                button(text(tr("Clear filters")).size(12)).on_press(pressed(Action::ClearFilters))].spacing(8).align_x(Alignment::Center).width(Fill).padding(30)).into();
        }
        col = col.push(text(crate::tr_format!("{} skills", "{} 项技能", "{} 項技能", fmt_count(rows.len()))).size(12).color(p.muted));
        col = col.push(grid(app, rows.iter().take(state.limit).copied().collect()));
        if rows.len() > state.limit { col = col.push(container(button(text(tr("More")).size(12)).on_press(pressed(Action::More)).style(ui::quiet_button)).center_x(Fill)); }
        return col.into();
    }
    // Discover: featured carousel, project skills, installed, then official shelves.
    let picks = featured();
    if !picks.is_empty() {
        col = col.push(text(tr("Discover Skills")).size(17).font(ui::medium())).push(hero(app, picks[state.hero % picks.len()], picks.len()));
    }
    if !state.local.is_empty() {
        let mut list = column![section(tr("In this project"), tr("Skills found in the open project folder."), None, p)].spacing(8);
        for skill in &state.local {
            list = list.push(container(column![text(skill["name"].as_str().unwrap_or_default().to_owned()).size(14).font(ui::medium()),
                text(skill["description"].as_str().unwrap_or_default().to_owned()).size(12).color(p.muted)].spacing(3)).padding(12).width(Fill)
                .style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
        }
        col = col.push(list);
    }
    let installed_rows: Vec<&Entry> = skill_catalog::entries().iter().filter(|e| installed(state, e) && e.featured == 0).collect();
    if !installed_rows.is_empty() {
        col = col.push(section(tr("Installed"), tr("Skills Mercury can use now. Switch one off to hide it from the agent."), Some(Action::InstalledOnly(true)), p))
            .push(grid(app, installed_rows.into_iter().take(SHELF).collect()));
    }
    let mut shelves: Vec<(&str, Vec<&Entry>)> = Vec::new();
    for e in skill_catalog::entries().iter().filter(|e| e.source == "optional") {
        match shelves.iter_mut().find(|(c, _)| *c == e.category) { Some((_, v)) => v.push(e), None => shelves.push((&e.category, vec![e])) }
    }
    shelves.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    for (category, items) in shelves.into_iter().take(6) {
        let facet = facet(category, items.len());
        col = col.push(section(category, &crate::tr_format!("Official skills for {}.", "适用于 {} 的官方技能。", "適用於 {} 的官方技能。", category.to_lowercase()), Some(Action::Category(facet)), p))
            .push(grid(app, items.into_iter().take(SHELF).collect()));
    }
    col = col.push(container(button(text(crate::tr_format!("Browse all {} skills", "浏览全部 {} 项技能", "瀏覽全部 {} 項技能", fmt_count(skill_catalog::entries().len()))).size(13)).padding([8, 14])
        .on_press(pressed(Action::SortBy(Sort::Name)))).center_x(Fill));
    col.into()
}

fn fmt_count(n: usize) -> String {
    let s = n.to_string(); let mut out = String::new();
    for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); } out.push(c); }
    out
}

fn section<'a>(title: &str, blurb: &str, see_all: Option<Action>, p: ui::Palette) -> Element<'a, Message> {
    let mut head = row![column![text(title.to_owned()).size(16).font(ui::medium()), text(blurb.to_owned()).size(12).color(p.muted)].spacing(2), Space::new().width(Fill)].align_y(Alignment::End);
    if let Some(action) = see_all {
        head = head.push(button(row![text(tr("See all")).size(12).color(p.accent), ui::icon("chevron-right", 11, p.accent)].spacing(3).align_y(Alignment::Center))
            .on_press(pressed(action)).style(ui::quiet_button));
    }
    container(head).padding(iced::Padding { top: 10.0, ..Default::default() }).into()
}

fn hero(app: &Mercury, entry: &'static Entry, count: usize) -> Element<'static, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let backdrop: Element<'static, Message> = match artwork(entry) {
        Some(handle) => image(handle).content_fit(ContentFit::Fill).width(Fill).height(260).into(),
        None => container(Space::new().width(Fill).height(260)).style(move |_| ui::panel(Color { a: 0.85, ..p.accent }, 0.0, None)).into(),
    };
    let shade = container(Space::new().width(Fill).height(260)).style(|_| container::Style {
        background: Some(iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(0.0)
            .add_stop(0.0, Color { a: 0.78, ..Color::BLACK }).add_stop(0.65, Color::TRANSPARENT)))), ..Default::default() });
    let action: Element<'static, Message> = install_control(state, entry, true, p);
    let info = column![
        text(tr("FEATURED")).size(10).font(ui::medium()).color(Color { a: 0.8, ..Color::WHITE }),
        text(entry.name.clone()).size(26).font(ui::medium()).color(Color::WHITE),
        text(clip(&entry.description, 140)).size(13).color(Color { a: 0.9, ..Color::WHITE }),
        row![action, button(text(tr("Details")).size(12).color(Color::WHITE)).padding([5, 12]).on_press(pressed(Action::Open(entry.id.clone())))
            .style(|_, _| button::Style { background: Some(Color { a: 0.18, ..Color::WHITE }.into()), text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() })].spacing(8),
    ].spacing(6).max_width(520);
    let arrow = |glyph: &'static str, step: isize| button(ui::icon(glyph, 14, Color::WHITE)).padding(6).on_press(pressed(Action::Hero(step)))
        .style(|_, _| button::Style { background: Some(Color { a: 0.25, ..Color::BLACK }.into()), text_color: Color::WHITE, border: Border { radius: 14.0.into(), ..Default::default() }, ..Default::default() });
    let mut dots = row![].spacing(5);
    for i in 0..count { let on = i == state.hero % count; dots = dots.push(container(Space::new().width(if on { 16 } else { 6 }).height(6))
        .style(move |_| ui::panel(Color { a: if on { 1.0 } else { 0.5 }, ..Color::WHITE }, 3.0, None))); }
    let overlay = column![
        row![Space::new().width(Fill), arrow("chevron-left", -1), arrow("chevron-right", 1)].spacing(6),
        Space::new().height(Fill),
        row![info, Space::new().width(Fill), dots].align_y(Alignment::End),
    ].padding(20).height(260);
    container(stack![backdrop, shade, overlay]).width(Fill).height(260).clip(true)
        .style(move |_| container::Style { border: Border { radius: 12.0.into(), width: 1.0, color: p.border }, ..Default::default() }).into()
}

fn clip(value: &str, max: usize) -> String {
    let flat = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max - 1).collect::<String>().trim_end()) }
}

fn install_control(state: &State, entry: &'static Entry, prominent: bool, p: ui::Palette) -> Element<'static, Message> {
    if installed(state, entry) {
        let on = enabled(state, entry); let id = entry.id.clone();
        return row![text(if on { tr("On") } else { tr("Off") }).size(11).color(if prominent { Color::WHITE } else { p.muted }),
            toggler(on).size(15).on_toggle(move |v| pressed(Action::Enable(id.clone(), v)))].spacing(5).align_y(Alignment::Center).into();
    }
    if state.installing.contains(&entry.id) { return text(tr("Installing…")).size(12).color(if prominent { Color::WHITE } else { p.muted }).into(); }
    if !skill_catalog::can_install(&entry.id) {
        return button(row![text(tr("Get")).size(12), ui::icon("link-external", 11, p.accent)].spacing(4)).padding([4, 10])
            .on_press_maybe((!entry.docs.is_empty()).then(|| Message::Link(entry.docs.clone()))).style(ui::quiet_button).into();
    }
    button(row![ui::icon("add", 12, Color::WHITE), text(tr("Install")).size(12).color(Color::WHITE)].spacing(4).align_y(Alignment::Center)).padding([4, 10])
        .on_press(pressed(Action::Install(entry.id.clone())))
        .style(move |_, status| button::Style { background: Some(Color { a: if status == button::Status::Hovered { 0.85 } else { 1.0 }, ..p.accent }.into()),
            text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }).into()
}

fn card(app: &Mercury, entry: &'static Entry) -> Element<'static, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let chip = |label: String| container(text(label).size(10).color(p.muted)).padding([2, 6]).style(move |_| ui::panel(p.secondary, 4.0, None));
    let mut tags = row![chip(source_label(&entry.source).to_owned())].spacing(5);
    if !entry.category.is_empty() && entry.category != "Other" { tags = tags.push(chip(entry.category.clone())); }
    let byline = if entry.author.is_empty() { String::new() } else { format!("{}{}", clip(&entry.author, 28), if entry.version.is_empty() { String::new() } else { format!(" · v{}", entry.version) }) };
    let content = column![
        tags,
        text(entry.name.clone()).size(14).font(ui::medium()),
        text(clip(&entry.description, 120)).size(12).color(p.muted).height(Length::Fixed(48.0)),
        row![text(byline).size(11).color(p.muted), Space::new().width(Fill), install_control(state, entry, false, p)].align_y(Alignment::Center),
    ].spacing(7);
    button(content).padding(14).width(Fill).on_press(pressed(Action::Open(entry.id.clone())))
        .style(move |_, status| button::Style { background: Some(p.card.into()), text_color: p.foreground,
            border: Border { radius: 10.0.into(), width: 1.0, color: if status == button::Status::Hovered { Color { a: 0.5, ..p.accent } } else { p.border } }, ..Default::default() }).into()
}

fn grid(app: &Mercury, entries: Vec<&'static Entry>) -> Element<'static, Message> {
    let mut rows = column![].spacing(12);
    for chunk in entries.chunks(3) {
        let mut line = row![].spacing(12);
        for entry in chunk { line = line.push(container(card(app, entry)).width(Fill)); }
        for _ in chunk.len()..3 { line = line.push(Space::new().width(Fill)); }
        rows = rows.push(line);
    }
    rows.into()
}

fn detail<'a>(app: &'a Mercury, id: &'a str) -> Element<'a, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let back = button(row![ui::icon("chevron-left", 12, p.muted), text(tr("Skills")).size(12).color(p.muted)].spacing(4).align_y(Alignment::Center))
        .on_press(pressed(Action::CloseDetail)).style(ui::quiet_button);
    let Some(entry) = skill_catalog::entries().iter().find(|e| e.id == id) else {
        return column![back, text(tr("This skill is no longer in the catalog.")).size(13)].spacing(12).into();
    };
    let mut meta = column![].spacing(4);
    for (label, value) in [(tr("Source"), source_label(&entry.source).to_owned()), (tr("Category"), entry.category.clone()), (tr("Author"), entry.author.clone()),
        (tr("Version"), entry.version.clone()), (tr("Platforms"), entry.platforms.join(", "))] {
        if !value.is_empty() { meta = meta.push(row![text(label).size(12).color(p.muted).width(90), text(value).size(12)]); }
    }
    let mut actions = row![install_control(state, entry, false, p)].spacing(8).align_y(Alignment::Center);
    if installed(state, entry) && entry.source != "built-in" {
        actions = actions.push(button(text(tr("Remove")).size(12)).padding([4, 10]).on_press(pressed(Action::Remove(entry.id.clone()))).style(ui::quiet_button));
    }
    if !entry.docs.is_empty() {
        actions = actions.push(button(row![text(tr("Documentation")).size(12).color(p.accent), ui::icon("link-external", 11, p.accent)].spacing(4))
            .on_press(Message::Link(entry.docs.clone())).style(ui::quiet_button));
    }
    let doc: Element<'a, Message> = match &state.document {
        Some(doc) => container(text(doc.as_str()).size(12).font(iced::Font::MONOSPACE)).padding(14).width(Fill)
            .style(move |_| ui::panel(p.secondary, 8.0, Some(p.border))).into(),
        None => text(if installed(state, entry) { tr("The skill document is not stored locally.") } else { tr("Install this skill to read its full instructions here.") }).size(12).color(p.muted).into(),
    };
    let mut col = column![back];
    if let Some(art) = artwork(entry) { col = col.push(container(image(art).content_fit(ContentFit::Fill).width(Fill).height(220)).clip(true)
        .style(|_| container::Style { border: Border { radius: 10.0.into(), ..Default::default() }, ..Default::default() })); }
    col.push(text(entry.name.clone()).size(24).font(ui::medium()))
        .push(text(entry.description.clone()).size(14).color(p.muted))
        .push(actions).push(rule::horizontal(1)).push(meta).push(doc).spacing(14).into()
}

struct PluginReview {
    id: uuid::Uuid,
    plugin: Plugin,
    check: Compatibility,
}

impl PluginReview {
    fn new(plugin: Plugin) -> Self {
        Self { id: uuid::Uuid::new_v4(), plugin, check: Compatibility::Unchecked }
    }
}

enum Compatibility {
    Unchecked,
    Checking,
    Checked(Result<std::sync::Arc<mercury_engine::plugins::ReviewedCatalogPlugin>, String>),
}

#[derive(Debug, PartialEq)]
enum Recheck<'a> {
    Reviewed(&'a Plugin),
    Moved(&'a Plugin),
    Withdrawn,
}

fn recheck<'a>(catalog: &'a [Plugin], reviewed: &Plugin) -> Recheck<'a> {
    match catalog.iter().find(|plugin| plugin.name == reviewed.name) {
        Some(plugin) if plugin == reviewed => Recheck::Reviewed(plugin),
        Some(plugin) => Recheck::Moved(plugin),
        None => Recheck::Withdrawn,
    }
}

fn plugin_review<'a>(app: &'a Mercury, review: &'a PluginReview) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let plugin = &review.plugin;
    let source = if plugin.entry.subdir.is_empty() { plugin.entry.repo.clone() } else { format!("{} · {}", plugin.entry.repo, plugin.entry.subdir) };
    let mut body = column![
        text(display(plugin)).size(18).font(ui::medium()),
        text(crate::tr_format!("Revision {}", "修订版 {}", "修訂版 {}", plugin.entry.sha)).size(12).color(p.muted),
        text(source).size(12).color(p.muted),
    ].spacing(8);
    if !plugin.platforms.is_empty() { body = body.push(text(crate::tr_format!("Runs on {}", "运行平台：{}", "執行平臺：{}", plugin.platforms.join(", "))).size(12).color(p.muted)); }
    body = body.push(text(if plugin.description.trim().is_empty() { tr("The catalog gives no description for this plugin.").to_owned() } else { plugin.description.clone() }).size(13));
    let check = match &review.check {
        Compatibility::Unchecked => button(text(tr("Check compatibility")).size(12)).on_press(pressed(Action::PluginCheckCompatibility)),
        Compatibility::Checking => button(text(tr("Checking package…")).size(12)),
        Compatibility::Checked(Err(error)) => {
            body = body.push(text(error).size(12));
            button(text(tr("Check again")).size(12)).on_press(pressed(Action::PluginCheckCompatibility))
        }
        Compatibility::Checked(Ok(prepared)) => {
            if let Some(areas) = &prepared.unavailable_desktop_areas {
                body = body.push(text(crate::tr_format!("Unavailable in Mercury: {areas}", "Mercury 不支持：{areas}", "Mercury 不支援：{areas}")).size(12));
            }
            button(text(review_install_label(&app.capabilities, plugin)).size(12))
                .on_press(pressed(Action::PluginConfirm(review.id)))
        }
    };
    body = body.push(row![
        check.padding([5, 12]),
        Space::new().width(Fill),
        button(text(tr("Cancel")).size(12)).padding([5, 10]).style(ui::quiet_button).on_press(pressed(Action::PluginReviewCancel)),
    ].spacing(8).align_y(Alignment::Center));
    container(body).padding(14).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))).into()
}

fn install_notice(p: &mercury_engine::plugins::Installed) -> String {
    let parts = [
        (!p.servers.is_empty()).then(|| crate::tr_format!("{} MCP server{}", "{} 台 MCP 服务器{}", "{} 臺 MCP 伺服器{}", p.servers.len(), crate::i18n::plural(p.servers.len()))),
        (!p.skills.is_empty()).then(|| crate::tr_format!("{} skill{}", "{} 项技能{}", "{} 項技能{}", p.skills.len(), crate::i18n::plural(p.skills.len()))),
    ];
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    crate::tr_format!("Installed {} at {}{}", "已将 {} 安装到 {}{}", "已將 {} 安裝到 {}{}", p.title, &p.sha[..8],
        if parts.is_empty() { String::new() } else { format!(" · {}", parts.join(" · ")) })
}

fn review_install_label(state: &State, plugin: &Plugin) -> &'static str {
    if state.plugins_installed.iter().any(|installed| installed.name == plugin.name) {
        tr("Update to this revision")
    } else {
        tr("Install this revision")
    }
}

fn display(plugin: &Plugin) -> String { if plugin.entry.title.is_empty() { plugin.name.clone() } else { plugin.entry.title.clone() } }

fn plugin_field_placeholder<'a>(
    field: &'a mercury_engine::plugins::Field,
    secret_state: Option<mercury_engine::plugins::SecretState>,
    clearing: bool,
) -> &'a str {
    if field.secret && clearing {
        tr("will clear on save")
    } else if secret_state == Some(mercury_engine::plugins::SecretState::Unreadable) {
        tr("saved (unreadable) · paste to replace")
    } else if secret_state == Some(mercury_engine::plugins::SecretState::Saved) {
        tr("saved · paste to replace")
    } else if field.default.is_empty() {
        &field.kind
    } else {
        &field.default
    }
}

fn plugin_detail<'a>(app: &'a Mercury, name: &'a str) -> Element<'a, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let root = app.library.as_ref().map(|l| l.root().to_owned()).unwrap_or_default();
    let Some(record) = state.plugins_installed.iter().find(|i| i.name == name) else { return Space::new().into() };
    let catalog = state.plugin_catalog.iter().find(|p| p.name == name);
    let busy = state.plugin_busy.contains(name);
    let mut actions = row![].spacing(8).align_y(Alignment::Center);
    if let Some(entry) = catalog && mercury_engine::plugins::update_available(record, &entry.entry.sha) {
        actions = actions.push(button(text(if busy { tr("Updating…") } else { tr("Update") }).size(12)).padding([5, 12]).on_press_maybe((!busy).then(|| pressed(Action::PluginReview(name.to_owned())))));
    }
    let http = mercury_engine::plugins::http_servers(&root, name).unwrap_or_default();
    if !http.is_empty() {
        let signed = mercury_engine::plugins::signed_in(&root, name);
        actions = actions.push(button(text(if busy { tr("Signing in…") } else if signed { tr("Sign in again") } else { tr("Sign in") }).size(12)).padding([5, 12]).style(ui::quiet_button)
            .on_press_maybe((!busy).then(|| pressed(Action::PluginSignIn(name.to_owned())))));
    }
    actions = actions.push(Space::new().width(Fill)).push(button(text(tr("Close")).size(12)).padding([5, 10]).style(ui::quiet_button).on_press(pressed(Action::PluginClose)));
    let facts = crate::tr_format!("{} · version {} · pinned {} · {} server{} · {} skill{}", "{} · 版本 {} · 已固定 {} · {} 台服务器{} · {} 项技能{}", "{} · 版本 {} · 已固定 {} · {} 臺伺服器{} · {} 項技能{}", if record.enabled { tr("On") } else { tr("Off") }, if record.version.is_empty() { "—" } else { &record.version },
        &record.sha[..record.sha.len().min(8)], record.servers.len(), crate::i18n::plural(record.servers.len()), record.skills.len(), crate::i18n::plural(record.skills.len()));
    let mut body = column![text(record.title.clone()).size(18).font(ui::medium()), text(facts).size(12).color(p.muted)].spacing(8);
    if !record.description.is_empty() { body = body.push(text(record.description.clone()).size(13).color(p.muted)); }
    if !record.skills.is_empty() { body = body.push(text(crate::tr_format!("Skills: {}", "技能：{}", "技能：{}", record.skills.join(", "))).size(12).color(p.muted)); }
    let schema = mercury_engine::plugins::config_schema(&root, name);
    if !schema.is_empty() {
        let secret_states = mercury_engine::plugins::secret_states(&root, name);
        body = body.push(text(tr("Settings")).size(13).font(ui::medium()));
        for field in schema {
            let value = state.plugin_form.get(&field.key).cloned().unwrap_or_default();
            let key = field.key.clone();
            let secret_state = field.secret.then(|| secret_states.get(&field.key).copied().unwrap_or(mercury_engine::plugins::SecretState::Unset));
            let clearing = state.plugin_clear_secrets.contains(&field.key);
            let placeholder = plugin_field_placeholder(&field, secret_state, clearing);
            let input = text_input(placeholder, &value).secure(field.secret).size(13).padding([6, 9]).width(320)
                .on_input(move |v| pressed(Action::PluginField(key.clone(), v)));
            let mut control = row![input].spacing(8).align_y(Alignment::Center);
            if matches!(secret_state, Some(mercury_engine::plugins::SecretState::Saved | mercury_engine::plugins::SecretState::Unreadable)) {
                let clear_key = field.key.clone();
                control = control.push(button(text(if clearing { tr("Undo") } else { tr("Clear") }).size(11)).padding([5, 9]).style(ui::quiet_button)
                    .on_press(pressed(Action::PluginClearSecret(clear_key))));
            }
            body = body.push(row![column![text(field.key.clone()).size(13), text(field.description.clone()).size(11).color(p.muted)].spacing(2).width(Fill), control].spacing(16).align_y(Alignment::Center));
        }
        body = body.push(row![Space::new().width(Fill), button(text(tr("Save settings")).size(12)).padding([5, 12]).on_press(pressed(Action::PluginSaveConfig))]);
    }
    body = body.push(actions);
    container(body).padding(16).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(Color { a: 0.4, ..p.accent }))).into()
}

/// "Plugins update at launch and daily · checked 3 hours ago  [Check now]" above the catalog.
fn update_line(app: &Mercury, p: ui::Palette) -> Element<'_, Message> {
    let state = &app.capabilities;
    let auto = app.profile_settings.saved.plugin_auto_update;
    let checked = state.plugin_updates.checked_at.map_or_else(|| tr("not checked yet").to_owned(), |at| crate::tr_format!("checked {}", "检查时间：{}", "檢查時間：{}", ago(chrono::Utc::now().timestamp() - at)));
    let mut line = format!("{} · {checked}", if auto { tr("Plugins update at launch and daily to the catalog’s versions") } else { tr("Automatic plugin updates are off") });
    if let Some(error) = &state.plugin_updates.catalog_error { line.push_str(&crate::tr_format!(" · newest catalog unavailable ({error})", " · 最新目录不可用（{error}）", " · 最新目錄不可用（{error}）")); }
    row![
        text(line).size(12).color(p.muted).width(Fill),
        button(text(if state.plugin_checking { tr("Checking…") } else { tr("Check now") }).size(12)).padding([4, 10]).style(ui::quiet_button)
            .on_press_maybe((!state.plugin_checking).then_some(pressed(Action::PluginsCheck))),
    ].spacing(10).align_y(Alignment::Center).into()
}

fn ago(seconds: i64) -> String {
    let (n, unit) = match seconds.max(0) { s if s < 90 => return tr("just now").into(), s if s < 5400 => (s / 60, tr("minute")), s if s < 129_600 => (s / 3600, tr("hour")), s => (s / 86_400, tr("day")) };
    crate::tr_format!("{n} {unit}{} ago", "{n} {unit}{}前", "{n} {unit}{}前", crate::i18n::plural(usize::try_from(n).unwrap_or(usize::MAX)))
}

/// Whether the plugin grid shows a catalog row in this view: an installed catalog default is
/// hidden from Market discovery, while the Installed only view keeps its controls and updates.
/// Removing the plugin makes it discoverable again.
fn market_row_shown(plugin: &Plugin, installed: bool, installed_only: bool) -> bool {
    if installed_only { installed } else { !installed || !plugin.default }
}

fn visible_plugins(state: &State) -> impl Iterator<Item = &Plugin> {
    state.plugin_catalog.iter().filter(|plugin| {
        let installed = state.plugins_installed.iter().any(|record| record.name == plugin.name);
        market_row_shown(plugin, installed, state.plugins_installed_only)
    })
}

fn plugin_categories(state: &State, stock: bool) -> Vec<Facet> {
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for plugin in visible_plugins(state) { *counts.entry(&plugin.category).or_default() += 1; }
    if stock { *counts.entry("Memory").or_default() += 1; }
    std::iter::once(all("All categories")).chain(counts.iter().map(|(c, n)| facet(c, *n))).collect()
}

fn plugins(app: &Mercury) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let installed = |name: &str| state.plugins_installed.iter().find(|i| i.name == name);
    let stock = mercury_gateway::stock_plugins::has_memory_plugin();
    let options = plugin_categories(state, stock);
    // Hiding the last default in a category removes that option. Use the
    // visible selection for both the picker and the grid until it returns.
    let selected = options.iter().find(|f| f.value == state.plugin_category)
        .or_else(|| options.first()).cloned();
    let category = selected.as_ref().and_then(|facet| facet.value.as_deref());
    let terms: Vec<String> = state.search.to_lowercase().split_whitespace().map(str::to_owned).collect();
    let rows: Vec<&Plugin> = visible_plugins(state).filter(|plugin| category.is_none_or(|c| plugin.category == c)
        && terms.iter().all(|t| plugin.name.to_lowercase().contains(t) || plugin.description.to_lowercase().contains(t))).collect();
    let show_reliquary = stock
        && category.is_none_or(|category| category == "Memory")
        && terms.iter().all(|term| "reliquary stock memory plugin".contains(term));
    let mut col = column![
        search_bar(tr("Search plugins…"), &state.search, p, pick_list(options, selected, |f| pressed(Action::PluginCategory(f))).text_size(12).padding([4, 8]).into()),
        row![text(crate::tr_format!("{} plugins · {} installed · Agent Plugins packages run here; Python plugins run in the built-in Python.", "{} 个插件 · 已安装 {} 个 · Agent Plugins 软件包在此运行，Python 插件使用内置 Python。", "{} 個外掛程式 · 已安裝 {} 個 · Agent Plugins 套件在此執行，Python 外掛程式使用內建 Python。", fmt_count(rows.len() + usize::from(show_reliquary)), rows.iter().filter(|plugin| installed(&plugin.name).is_some()).count() + usize::from(show_reliquary))).size(12).color(p.muted).width(Fill),
            toggler(state.plugins_installed_only).label(tr("Installed only")).text_size(12).size(16).on_toggle(|v| pressed(Action::PluginsInstalledOnly(v)))].align_y(Alignment::Center),
    ].spacing(14);
    col = col.push(update_line(app, p));
    if let Some(error) = &state.error { col = col.push(text(error.clone()).size(12).color(Color::from_rgb8(0xd1, 0x43, 0x43))); }
    else if let Some(notice) = &state.notice { col = col.push(text(notice.clone()).size(12).color(p.muted)); }
    if show_reliquary {
        let details = column![
            text("Reliquary").size(14).font(ui::medium()),
            text(tr("Stock memory plugin for this profile’s General and project memories.")).size(12).color(p.muted),
        ].spacing(4).width(Fill);
        col = col.push(container(row![
            details,
            button(text(tr("Configure")).size(12)).style(ui::quiet_button)
                .on_press(Message::SettingsView(super::settings::View::Memory)),
        ].spacing(12).align_y(Alignment::Center)).padding(14).style(move |_| ui::panel(p.card, 8.0, None)));
    }
    if !state.gateway_plugins.is_empty() {
        let mut statuses=column![text(tr("Plugin runtime status")).size(13).font(ui::medium())].spacing(6);
        for plugin in &state.gateway_plugins {
            let title=plugin["title"].as_str().or(plugin["id"].as_str()).unwrap_or(tr("Plugin"));
            let issue=plugin["issue"].as_str();
            let unsupported=plugin["unsupported"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let conflicts=plugin["conflicts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let detail=issue.map(str::to_owned).or_else(||(!unsupported.is_empty()).then(||crate::tr_format!("Unsupported: {unsupported}", "不支持：{unsupported}", "不支援：{unsupported}"))).or_else(||(!conflicts.is_empty()).then(||crate::tr_format!("Command conflicts: {conflicts}", "命令冲突：{conflicts}", "命令沖突：{conflicts}"))).unwrap_or_else(||tr("Ready").into());
            statuses=statuses.push(row![text(title.to_owned()).size(12).width(180),text(detail).size(12).color(if issue.is_some(){Color::from_rgb8(0xd1,0x43,0x43)}else{p.muted})].spacing(10));
            for contribution in plugin["contributions"].as_array().into_iter().flatten() {
                let Some(key) = contribution["key"].as_str() else { continue };
                let boundary = match contribution["activation"].as_str() {
                    Some("now") => tr("Active now"),
                    Some("reload") => tr("Applies on plugin reload"),
                    Some("next_session") => tr("Applies to new chats"),
                    _ => continue,
                };
                let kind = contribution["kind"].as_str().unwrap_or("contribution").replace('_', " ");
                statuses = statuses.push(row![
                    text(format!("{kind} · {key}")).size(11).width(180),
                    text(boundary).size(11).color(p.muted),
                ].spacing(10));
            }
        }
        col=col.push(container(statuses).padding(14).width(Fill).style(move |_|ui::panel(p.card,8.0,Some(p.border))));
    }
    if !state.plugin_pages.is_empty() {
        let mut list = column![text(tr("Plugin pages")).size(13).font(ui::medium())].spacing(6);
        for page in &state.plugin_pages {
            list = list.push(row![text(page.id.clone()).size(12).width(Fill),
                button(text(tr("Open")).size(12)).style(ui::quiet_button).on_press(Message::OpenPluginPage(page.clone()))].align_y(Alignment::Center));
        }
        col = col.push(container(list).padding(14).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))));
    }
    if let Some(review) = &state.plugin_review { col = col.push(plugin_review(app, review)); }
    if let Some(name) = &state.plugin_detail { col = col.push(plugin_detail(app, name)); }
    let mut grid = column![].spacing(12);
    for chunk in rows.iter().take(state.limit).collect::<Vec<_>>().chunks(3) {
        let mut line = row![].spacing(12);
        for plugin in chunk {
            let busy = state.plugin_busy.contains(&plugin.name);
            let control: Element<'_, Message> = match installed(&plugin.name) {
                Some(record) => row![
                    toggler(record.enabled).size(14).on_toggle({ let n = plugin.name.clone(); move |v| pressed(Action::PluginEnable(n.clone(), v)) }),
                    button(text(tr("Remove")).size(11)).padding([2, 6]).style(ui::quiet_button).on_press(pressed(Action::PluginRemove(plugin.name.clone()))),
                ].spacing(4).align_y(Alignment::Center).into(),
                None if busy => text(tr("Installing…")).size(11).color(p.muted).into(),
                None if plugin.entry.sha.is_empty() => Space::new().into(),
                None => button(row![ui::icon("add", 11, p.foreground), text(tr("Install")).size(11)].spacing(3).align_y(Alignment::Center)).padding([2, 7])
                    .style(ui::quiet_button).on_press(pressed(Action::PluginReview(plugin.name.clone()))).into(),
            };
            let body = column![
                row![container(text(plugin.category.clone()).size(10).color(p.muted)).padding([2, 6]).style(move |_| ui::panel(p.secondary, 4.0, None)), Space::new().width(Fill), control].align_y(Alignment::Center),
                // Fixed slots keep every card in a row the same height: two lines of title,
                // three of description.
                text(display(plugin)).size(14).font(ui::medium()).height(Length::Fixed(38.0)),
                text(clip(&plugin.description, 100)).size(12).color(p.muted).height(Length::Fixed(48.0)),
            ].spacing(7);
            let open = if installed(&plugin.name).is_some() { Some(pressed(Action::PluginOpen(plugin.name.clone()))) } else { (!plugin.url.is_empty()).then(|| Message::Link(plugin.url.clone())) };
            line = line.push(button(body).padding(14).width(Fill).on_press_maybe(open)
                .style(move |_, status| button::Style { background: Some(p.card.into()), text_color: p.foreground,
                    border: Border { radius: 10.0.into(), width: 1.0, color: if status == button::Status::Hovered { Color { a: 0.5, ..p.accent } } else { p.border } }, ..Default::default() }));
        }
        for _ in chunk.len()..3 { line = line.push(Space::new().width(Fill)); }
        grid = grid.push(line);
    }
    col = col.push(grid);
    if rows.len() > state.limit { col = col.push(container(button(text(tr("More")).size(12)).on_press(pressed(Action::More)).style(ui::quiet_button)).center_x(Fill)); }
    col.into()
}

fn can_discover(state: &State) -> bool {
    !state.busy && !state.url.is_empty() && state.url == state.saved_url && state.token.is_empty()
}

fn connectors(app: &Mercury) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let configured = app.library.is_some() && !state.url.is_empty();
    let token_hint = if state.has_token { tr("Saved token · enter a replacement") } else { tr("Bearer token (optional)") };
    let input = |placeholder: &str, value: &str| text_input(placeholder, value).size(13).padding([7, 10]);
    let mut card = column![
        row![ui::icon("plug", 16, p.accent), column![text(tr("MCP server")).size(15).font(ui::medium()),
            text(tr("Connect a Streamable HTTP MCP server for this profile.")).size(12).color(p.muted)].spacing(2)].spacing(10),
        input("https://example.com/mcp", &state.url).on_input(|s| pressed(Action::Url(s))),
        input(token_hint, &state.token).secure(true).on_input(|s| pressed(Action::Token(s))),
        row![toggler(app.profile_settings.saved.external_memory_connector).size(15)
            .on_toggle(|on| pressed(Action::Toolset("external_memory_connector", on))),
            column![text(tr("Use as external memory provider")).size(13),
                text(tr("Offer this server’s tools only when External (MCP) is selected in Memory & Context.")).size(12).color(p.muted)
            ].spacing(2)].spacing(8).align_y(Alignment::Center),
        row![button(text(tr("Save")).size(12)).padding([5, 12]).on_press(pressed(Action::Save(false))),
            button(text(tr("Discover tools")).size(12)).padding([5, 12]).on_press_maybe((configured && can_discover(state)).then_some(pressed(Action::DiscoverTools))),
            Space::new().width(Fill),
            button(text(tr("Disconnect")).size(12)).padding([5, 12]).style(ui::quiet_button).on_press_maybe(configured.then_some(pressed(Action::Save(true))))].spacing(8),
    ].spacing(12);
    if state.environment && configured { card = card.push(text(tr("Using the endpoint from MERCURY_MCP_URL.")).size(12).color(p.muted)); }
    if state.busy { card = card.push(text(tr("Discovering tools…")).size(12).color(p.muted)); }
    if !state.tools.is_empty() {
        let mut list = column![text(crate::tr_format!("{} tools", "{} 个工具", "{} 個工具", state.tools.len())).size(12).color(p.muted)].spacing(4);
        for name in &state.tools { list = list.push(row![ui::icon("tools", 12, p.muted), text(name.as_str()).size(13)].spacing(6)); }
        card = card.push(list);
    }
    let enabled = app.profile_settings.saved.mcp_tools;
    column![container(card).padding(18).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))),
        row![toggler(enabled).size(15).on_toggle(|on| pressed(Action::Toolset("mcp_tools", on))), text(tr("Offer MCP tools to Mercury")).size(13)].spacing(8).align_y(Alignment::Center),
    ].spacing(14).into()
}

const TOOLSETS: [(&str, &str, &str); 7] = [
    ("clock_tools", "System clock", "Read the local date and time."),
    ("file_tools", "Files", "List, search, read and write files in the open project."),
    ("skill_tools", "Skills", "Discover and read installed skills."),
    ("memory_tool", "Memory", "Use the selected provider’s memory tools."),
    ("web_tools", "Web research", "Search the configured provider and read public pages."),
    ("media_tools", "Media", "Ask about images and PDFs, generate images and speak text."),
    ("mcp_tools", "MCP", "Tools from the connected MCP server."),
];

fn toolset_specs(image_generation: bool) -> Vec<serde_json::Value> {
    let mut specs = tools::tool_specs();
    specs.extend(
        mercury_engine::media_tools::TOOLS
            .iter()
            .filter(|name| **name != "image_generate" || image_generation)
            .filter_map(|name| mercury_engine::media_tools::spec(name)),
    );
    specs
}

fn toolsets(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let saved = &app.profile_settings.saved;
    let specs = toolset_specs(cfg!(feature = "image-generation"));
    let mut col = column![text(tr("Switch a toolset off to stop Mercury from requesting its tools. Changes apply to the next message.")).size(12).color(p.muted)].spacing(12);
    for (key, title, blurb) in TOOLSETS {
        let on = serde_json::to_value(saved).ok().and_then(|v| v[key].as_bool()).unwrap_or(false);
        let members: Vec<String> = specs.iter().filter_map(|s| s["function"]["name"].as_str()).filter(|name| {
            let mut probe = serde_json::to_value(saved).unwrap_or_default();
            for (k, _, _) in TOOLSETS { probe[k] = json!(k == key); }
            serde_json::from_value::<ProfileSettings>(probe).is_ok_and(|s| s.tool_enabled(name))
        }).map(str::to_owned).collect();
        let tools_line = if members.is_empty() { String::new() } else { members.join(" · ") };
        col = col.push(container(row![
            column![text(tr(title)).size(14).font(ui::medium()), text(tr(blurb)).size(12).color(p.muted), text(tools_line).size(11).color(p.muted).font(iced::Font::MONOSPACE)].spacing(3).width(Fill),
            toggler(on).size(16).on_toggle(move |v| pressed(Action::Toolset(key, v))),
        ].align_y(Alignment::Center)).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    #[cfg(feature = "warlock")]
    {
        let state = &app.capabilities;
        let enabled = saved.warlock.as_ref().is_some_and(|config| config.enabled);
        let mut warlock = column![
            row![
                column![text("Warlock").size(14).font(ui::medium()),
                    text(tr("Repository indexing, graph queries, and architecture policy")).size(12).color(p.muted)].width(Fill),
                toggler(enabled).size(16).on_toggle(|on| pressed(Action::WarlockEnable(on))),
            ].align_y(Alignment::Center),
            row![
                toggler(saved.warlock.as_ref().is_some_and(|config| config.use_mcp))
                    .size(15).on_toggle(|on| pressed(Action::WarlockUseMcp(on))),
                text(tr("Use MCP for Warlock")).size(13),
            ].spacing(8).align_y(Alignment::Center),
            row![
                text_input(tr("Absolute path to Warlock bundle"), &state.warlock_bundle)
                    .on_input(|value| pressed(Action::WarlockBundle(value))).size(13).padding([7, 10]).width(Fill),
                button(text(tr("Save bundle")).size(13)).on_press(pressed(Action::WarlockSaveBundle)),
                button(text(if state.warlock_manual { tr("Hide manual") } else { tr("Manual") }).size(13))
                    .on_press(pressed(Action::WarlockManual)),
            ].spacing(8).align_y(Alignment::Center),
        ].spacing(8);
        if state.warlock_manual {
            let manual = mercury_engine::warlock_help(&json!({"topic":"manual"}));
            warlock = warlock.push(text(manual["text"].as_str().unwrap_or_default().to_owned()).size(13));
        }
        col = col.push(container(warlock).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    col.into()
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn bundled_catalog_artwork_is_stored_pre_cropped_to_the_hero_aspect() {
        for (name, bytes) in [("card one", ART_ONE), ("feature", ART_FEATURE), ("main", ART_MAIN), ("card two", ART_TWO)] {
            let decoded = ::image::load_from_memory(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (w, h) = (decoded.width(), decoded.height());
            assert_eq!((w as f32 / HERO_ASPECT) as u32, h, "{name} is {w}x{h}, not pre-cropped to the hero banner");
            assert!(matches!(crop(bytes, HERO_ASPECT), image::Handle::Rgba { width, height, .. } if (width, height) == (w, h)), "{name} should not be cropped again");
        }
    }

    #[test]
    fn toolsets_include_native_media_and_only_bundled_image_generation() {
        for image_generation in [false, true] {
            let specs = toolset_specs(image_generation);
            let offered = |name: &str| specs.iter().any(|spec| spec["function"]["name"] == name);
            for name in ["web_search", "web_extract", "vision_analyze", "text_to_speech"] {
                assert!(offered(name), "{name}");
            }
            assert_eq!(offered("image_generate"), image_generation);
        }
    }

    #[test]
    fn plugin_install_notice_lists_only_nonempty_counts() {
        use crate::i18n::{Language, activate};
        let mut plugin = mercury_engine::plugins::Installed {
            title: "Kit".into(), sha: "abcdef01".repeat(5), ..Default::default()
        };
        assert_eq!(install_notice(&plugin), "Installed Kit at abcdef01");
        plugin.servers.push("docs".into());
        assert_eq!(install_notice(&plugin), "Installed Kit at abcdef01 · 1 MCP server");
        plugin.skills = vec!["search".into(), "summary".into()];
        assert_eq!(install_notice(&plugin), "Installed Kit at abcdef01 · 1 MCP server · 2 skills");
        activate(Some(Language::Simplified));
        assert_eq!(install_notice(&plugin), "已将 Kit 安装到 abcdef01 · 1 台 MCP 服务器 · 2 项技能");
        plugin.servers.clear();
        activate(Some(Language::Traditional));
        assert_eq!(install_notice(&plugin), "已將 Kit 安裝到 abcdef01 · 2 項技能");
        activate(None);
    }

    #[test]
    fn plugin_check_age_uses_localized_units_at_each_cutoff() {
        use crate::i18n::{Language, activate};
        let seconds = [-1, 89, 90, 5399, 5400, 129_599, 129_600, 172_800];
        for (language, labels) in [
            (Language::English, ["just now", "just now", "1 minute ago", "89 minutes ago", "1 hour ago", "35 hours ago", "1 day ago", "2 days ago"]),
            (Language::Simplified, ["刚刚", "刚刚", "1 分钟前", "89 分钟前", "1 小时前", "35 小时前", "1 天前", "2 天前"]),
            (Language::Traditional, ["剛剛", "剛剛", "1 分鐘前", "89 分鐘前", "1 小時前", "35 小時前", "1 天前", "2 天前"]),
        ] {
            activate(Some(language));
            assert_eq!(seconds.map(ago), labels);
        }
        activate(None);
    }

    #[test]
    fn loaded_skill_filters_follow_language_changes_without_recounting() {
        crate::interaction_tests::isolated_ui_test(|| {
            use crate::i18n::{Language, activate};
            let (mut app, _boot) = Mercury::new();
            let entries = skill_catalog::entries();
            let official = entries.iter().filter(|e| skill_catalog::is_official(&e.source)).count();
            app.capabilities.loading = true;
            let _ = update(&mut app, Action::Loaded(Ok(entries.len())));
            let state = &app.capabilities;
            assert!(state.loaded && !state.loading);
            assert_eq!(state.sources[1].value.as_deref(), Some("Official"));
            let source = state.sources[2].value.as_deref().unwrap();
            let category = state.categories[1].value.as_deref().unwrap();
            let source_count = entries.iter().filter(|e| e.source == source).count();
            let category_count = entries.iter().filter(|e| e.category == category).count();
            for (language, sources, categories, label) in [
                (Language::Simplified, "所有来源", "所有类别", "官方"),
                (Language::Traditional, "所有來源", "所有類別", "官方"),
                (Language::English, "All sources", "All categories", "Official"),
            ] {
                activate(Some(language));
                assert_eq!(state.sources[0].to_string(), sources);
                assert_eq!(state.categories[0].to_string(), categories);
                assert_eq!(state.sources[1].to_string(), format!("{label} · {official}"));
                assert_eq!(state.sources[2].to_string(), format!("{} · {source_count}", tr(source)));
                assert_eq!(state.categories[1].to_string(), format!("{} · {category_count}", tr(category)));
            }
        });
    }

    #[test]
    fn localized_catalog_counts_preserve_the_source_filter() {
        use crate::i18n::{Language, activate};
        activate(Some(Language::Traditional));
        let source = facet("Official", 12);
        assert_eq!(source.to_string(), "官方 · 12");
        assert_eq!(source.value.as_deref(), Some("Official"));
        assert_eq!([999, 1000, 1_000_001].map(fmt_count), ["999", "1,000", "1,000,001"]);
        activate(None);
    }

    fn row(name: &str, sha: char, description: &str) -> Plugin {
        let entry = mercury_engine::plugins::CatalogEntry {
            name: name.into(), title: format!("{name} title"), repo: "https://github.com/example/plugin".into(),
            sha: sha.to_string().repeat(40), subdir: String::new(),
        };
        Plugin { name: name.into(), description: description.into(), category: "tools".into(), url: String::new(), platforms: vec![], default: false, entry }
    }

    #[test]
    fn category_labels_count_only_the_rows_visible_in_the_current_view() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let mut bundled = row("bundled", 'a', "Bundled");
            bundled.default = true;
            app.capabilities.plugin_catalog = vec![bundled, row("one", 'b', "One"), row("two", 'c', "Two")];
            app.capabilities.plugins_installed = vec![mercury_engine::plugins::Installed {
                name: "bundled".into(), sha: 'a'.to_string().repeat(40), enabled: true, ..Default::default()
            }];
            let labels = |app: &Mercury| plugin_categories(&app.capabilities, true).into_iter()
                .map(|category| category.to_string()).collect::<Vec<_>>();
            assert_eq!(labels(&app), ["All categories", "Memory · 1", "tools · 2"]);
            let without_stock = plugin_categories(&app.capabilities, false).into_iter()
                .map(|category| category.to_string()).collect::<Vec<_>>();
            assert_eq!(without_stock, ["All categories", "tools · 2"]);
            let _ = update(&mut app, Action::PluginsInstalledOnly(true));
            assert_eq!(labels(&app), ["All categories", "Memory · 1", "tools · 1"]);
        });
    }

    #[cfg(feature = "reliquary")]
    #[test]
    fn stock_memory_card_requires_both_the_selected_category_and_search_terms() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            assert!(mercury_gateway::stock_plugins::has_memory_plugin());
            app.capabilities.plugin_catalog = vec![row("one", 'b', "One")];
            app.capabilities.plugins_installed.clear();
            let shown = |app: &Mercury| crate::interaction_tests::element_texts(plugins(app))
                .iter().any(|line| line == "Reliquary");
            app.capabilities.search = "Reliquary".into();
            let _ = update(&mut app, Action::PluginCategory(facet("Memory", 1)));
            assert!(shown(&app));
            let _ = update(&mut app, Action::PluginCategory(facet("tools", 1)));
            assert!(!shown(&app));
            let _ = update(&mut app, Action::PluginCategory(facet("Memory", 1)));
            app.capabilities.search = "unrelated".into();
            assert!(!shown(&app));
        });
    }

    #[test]
    fn an_installed_catalog_default_leaves_the_market_but_keeps_its_installed_controls() {
        let mut weather = row("weather", 'a', "Weather");
        weather.default = true;
        weather.category = "Forecast".into();
        let other = row("other", 'b', "Other");
        assert!(market_row_shown(&weather, false, false), "an uninstalled default stays discoverable");
        assert!(!market_row_shown(&weather, true, false), "an installed default leaves the market");
        assert!(market_row_shown(&weather, true, true), "the installed view keeps it");
        assert!(!market_row_shown(&other, false, true), "installed counts exclude uninstalled rows");
        assert!(market_row_shown(&other, true, false), "an installed ordinary plugin keeps its market card");

        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.capabilities.limit = PAGE;
            app.capabilities.plugin_catalog = vec![weather.clone(), other];
            app.capabilities.plugin_category = Some(weather.category.clone());
            app.capabilities.plugins_installed = vec![mercury_engine::plugins::Installed {
                name: "weather".into(), title: "Weather".into(), sha: 'a'.to_string().repeat(40), enabled: true, ..Default::default()
            }];
            let market = crate::interaction_tests::element_texts(plugins(&app));
            assert!(market.iter().any(|line| line == "other title"), "{market:?}");
            assert!(market.iter().all(|line| line != "weather title" && line != "Remove"), "{market:?}");

            let _ = update(&mut app, Action::PluginsInstalledOnly(true));
            let installed = crate::interaction_tests::element_texts(plugins(&app));
            assert!(installed.iter().any(|line| line == "weather title"), "{installed:?}");
            assert!(!installed.iter().any(|line| line == "other title"), "{installed:?}");
            assert!(installed.iter().any(|line| line == "Remove"), "{installed:?}");

            app.capabilities.plugins_installed.clear();
            let _ = update(&mut app, Action::PluginsInstalledOnly(false));
            let again = crate::interaction_tests::element_texts(plugins(&app));
            assert!(again.iter().any(|line| line == "weather title"), "{again:?}");
            assert!(again.iter().any(|line| line == "Install"), "{again:?}");
        });
    }

    #[test]
    fn an_offline_installed_plugin_without_a_default_flag_keeps_its_remove_button() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.capabilities.plugin_catalog = vec![row("offline-only", 'a', "Offline only")];
            app.capabilities.plugin_updates.catalog_error = Some("offline".into());
            app.capabilities.plugins_installed = vec![mercury_engine::plugins::Installed {
                name: "offline-only".into(), sha: 'a'.to_string().repeat(40), enabled: true, ..Default::default()
            }];
            let _ = update(&mut app, Action::PluginsInstalledOnly(true));
            let messages = crate::interaction_tests::click_label(plugins(&app), "Remove");
            assert!(matches!(messages.as_slice(), [Message::Capability(Action::PluginRemove(name))] if name == "offline-only"), "{messages:?}");
        });
    }

    #[test]
    fn a_confirmed_review_installs_only_the_revision_that_was_shown() {
        let reviewed = row("kit", 'a', "");
        let same = [row("kit", 'a', "")];
        assert_eq!(recheck(&same, &reviewed), Recheck::Reviewed(&same[0]));
        let moved = [row("kit", 'b', "")];
        assert_eq!(recheck(&moved, &reviewed), Recheck::Moved(&moved[0]), "a refresh during confirmation goes back to review");
        let mut disclosure = same.clone();
        disclosure[0].description = "A new disclosure for the same revision.".into();
        assert_eq!(recheck(&disclosure, &reviewed), Recheck::Moved(&disclosure[0]));
        assert_eq!(recheck(&[row("other", 'a', "")], &reviewed), Recheck::Withdrawn);
    }

    #[test]
    fn an_installed_plugin_reviews_its_update_and_sign_in_results_settle() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let mut newer = row("kit", 'b', "Kit");
            newer.platforms = vec!["windows".into()];
            app.capabilities.plugin_catalog = vec![newer, row("fresh", 'c', "Fresh")];
            app.capabilities.plugins_installed = vec![mercury_engine::plugins::Installed {
                name: "kit".into(), title: "Kit".into(), sha: 'a'.to_string().repeat(40), enabled: true, ..Default::default()
            }];

            // The detail panel's Update opens the review, which names it an update.
            let pressed_update = crate::interaction_tests::click_label(plugin_detail(&app, "kit"), "Update");
            assert!(matches!(pressed_update.as_slice(), [Message::Capability(Action::PluginReview(name))] if name == "kit"), "{pressed_update:?}");
            let _ = update(&mut app, Action::PluginReview("kit".into()));
            let reviewed = crate::interaction_tests::element_texts(plugin_review(&app, app.capabilities.plugin_review.as_ref().unwrap()));
            assert!(reviewed.iter().any(|line| line == "Check compatibility"));
            assert!(reviewed.iter().any(|line| line == "Runs on windows"));
            assert_eq!(review_install_label(&app.capabilities, &app.capabilities.plugin_review.as_ref().unwrap().plugin), "Update to this revision");
            let _ = update(&mut app, Action::PluginReview("fresh".into()));
            let install = crate::interaction_tests::element_texts(plugin_review(&app, app.capabilities.plugin_review.as_ref().unwrap()));
            assert!(install.iter().any(|line| line == "Check compatibility"));
            assert_eq!(review_install_label(&app.capabilities, &app.capabilities.plugin_review.as_ref().unwrap().plugin), "Install this revision");
            assert!(install.iter().all(|line| !line.starts_with("Runs on")), "a plugin for every system names none");

            app.capabilities.plugin_busy.insert("kit".into());
            let _ = update(&mut app, Action::PluginSignedIn("kit".into(), Ok(2)));
            assert!(app.capabilities.plugin_busy.is_empty());
            assert_eq!(app.capabilities.notice.as_deref(), Some("Signed in to 2 servers."));
        });
    }

    #[test]
    fn catalog_controls_schedule_refreshes_only_when_requested() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.profile_settings.saved.plugin_auto_update = false;
            assert_eq!(at_launch(&app).units(), 0);
            app.profile_settings.saved.plugin_auto_update = true;
            assert!(at_launch(&app).units() > 0);
            app.capabilities.plugin_catalog.clear();
            let _ = update(&mut app, Action::LaunchPluginsChecked(Ok(Default::default())));
            assert!(!app.capabilities.plugin_catalog.is_empty());

            // Inspect the tasks without polling a network future.
            assert!(update(&mut app, Action::PluginsCheck).units() > 0);
            assert!(app.capabilities.plugin_checking);
            assert_eq!(update(&mut app, Action::PluginsCheck).units(), 0);
            assert!(update(&mut app, Action::PluginRemove("kit".into())).units() > 0);
            assert!(app.capabilities.plugin_busy.contains("kit"));
            assert!(update(&mut app, Action::PluginSignIn("other".into())).units() > 0);
            assert!(app.capabilities.plugin_busy.contains("other"));
        });
    }

    #[test]
    fn a_window_keeps_its_opened_profile_for_tool_and_plugin_edits() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let registry = app.library.as_ref().unwrap().registry().unwrap();
            let home = registry.create_profile("work").unwrap().path;
            app.library = Some(mercury_library::Library::open(&home).unwrap());
            let _ = update(&mut app, Action::Toolset("clock_tools", false));
            assert!(!ProfileSettings::load(&home).unwrap().clock_tools);
            registry.rename_profile("work", "office").unwrap();
            registry.create_profile("work").unwrap();
            let _ = update(&mut app, Action::Toolset("clock_tools", false));
            assert!(ProfileSettings::load(&home).unwrap().clock_tools);
            app.capabilities.error = None;
            let _ = update(&mut app, Action::PluginEnable("kit".into(), false));
            assert!(app.capabilities.error.as_deref().unwrap().contains("created again"));
            app.capabilities.error = None;
            let _ = update(&mut app, Action::Save(true));
            assert!(app.capabilities.error.as_deref().unwrap().contains("created again"));
            assert!(!home.join("plugins").exists());
        });
    }

    #[test]
    fn install_shows_the_whole_disclosure_and_starts_nothing_until_confirmed() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let disclosure = format!("{} Reviewer note: it reads your clipboard and runs only on Windows.", "A pet that lives on the desktop. ".repeat(6));
            assert!(disclosure.chars().count() > 100, "longer than the card preview");
            app.capabilities.plugin_catalog = vec![row("fixture-pet", 'c', &disclosure)];

            let _ = update(&mut app, Action::PluginReview("fixture-pet".into()));
            let id = app.capabilities.plugin_review.as_ref().unwrap().id;
            assert_eq!(app.capabilities.plugin_review.as_ref().unwrap().plugin.entry.sha, 'c'.to_string().repeat(40));
            assert!(app.capabilities.plugin_busy.is_empty(), "reviewing installs nothing");
            let shown = crate::interaction_tests::element_texts(plugins(&app));
            assert!(shown.iter().any(|line| line == &disclosure), "the full description is shown");
            assert!(shown.iter().any(|line| line == &format!("Revision {}", 'c'.to_string().repeat(40))));

            let _ = update(&mut app, Action::PluginReviewCancel);
            assert!(app.capabilities.plugin_review.is_none());
            assert!(app.capabilities.plugin_busy.is_empty(), "cancelling installs nothing");

            // The fixture row is not in this profile's catalog on disk: confirming finds it withdrawn.
            let _ = update(&mut app, Action::PluginReview("fixture-pet".into()));
            let active = app.capabilities.plugin_review.as_ref().unwrap().id;
            let _ = update(&mut app, Action::PluginCheckCompatibility);
            let _ = update(&mut app, Action::PluginCompatibilityChecked(id, Err("Canceled review".into())));
            assert!(matches!(app.capabilities.plugin_review.as_ref().unwrap().check, Compatibility::Checking));
            let _ = update(&mut app, Action::PluginCompatibilityChecked(active, Err("Composer buttons are unavailable in Mercury.".into())));
            let shown = crate::interaction_tests::element_texts(plugins(&app));
            assert!(shown.iter().any(|line| line == "Composer buttons are unavailable in Mercury."));
            assert!(shown.iter().all(|line| line != "Install this revision"));

            // A concurrent operation for this plugin leaves the current review available.
            app.capabilities.plugin_busy.insert("fixture-pet".into());
            let _ = update(&mut app, Action::PluginConfirm(active));
            assert_eq!(app.capabilities.plugin_review.as_ref().unwrap().id, active);
            app.capabilities.plugin_busy.remove("fixture-pet");
            let _ = update(&mut app, Action::PluginConfirm(active));
            assert!(app.capabilities.plugin_review.is_none());
            assert!(app.capabilities.plugin_busy.is_empty(), "a withdrawn revision is not installed");
            assert!(app.capabilities.error.as_deref().is_some_and(|error| error.contains("no longer offered")));
        });
    }

    #[test]
    fn plugin_runtime_view_describes_each_activation_boundary() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.capabilities.gateway_plugins = vec![json!({
                "id":"fixture", "title":"Fixture",
                "contributions":[
                    {"kind":"command","key":"inspect","activation":"now"},
                    {"kind":"provider","key":"route","activation":"reload"},
                    {"kind":"context_reference","key":"guide","activation":"next_session"},
                    {"kind":"tool","key":"unknown-fixture","activation":"unexpected"},
                ],
            })];
            let rows = crate::interaction_tests::element_texts(plugins(&app));
            assert!(rows.iter().any(|row| row == "Active now"));
            assert!(rows.iter().any(|row| row == "Applies on plugin reload"));
            assert!(rows.iter().any(|row| row == "Applies to new chats"));
            assert!(rows.iter().any(|row| row == "context reference · guide"));
            assert!(rows.iter().all(|row| !row.contains("unknown-fixture")));
        });
    }
    #[test]
    fn name_sort_opens_the_full_skill_catalog() {
        let state = State { sort:Sort::Name, ..Default::default() };
        assert!(narrowed(&state));
        assert_eq!(filtered(&state).len(), skill_catalog::entries().len());
    }

    #[test]
    fn completed_install_refreshes_only_the_selected_skill() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let id = "example/notes".to_owned();
            let status = skill_catalog::put_documents(app.library.as_ref().unwrap().root(),
                "example/", vec![(id.clone(), "Notes guide".into())]).unwrap();
            app.capabilities.detail = Some(id.clone());
            app.capabilities.installing.insert(id.clone());
            let _ = update(&mut app, Action::Installed(id.clone(), Ok(status.clone())));
            assert!(!app.capabilities.installing.contains(&id));
            assert!(app.capabilities.status.installed.contains(&id));
            assert_eq!(app.capabilities.notice.as_deref(), Some("Installed notes. Mercury can use it in your next message."));
            assert_eq!(app.capabilities.document.as_deref(), Some("Notes guide"));

            app.capabilities.detail = Some("example/calendar".into());
            app.capabilities.document = Some("Calendar guide".into());
            let _ = update(&mut app, Action::Installed(id, Ok(status)));
            assert_eq!(app.capabilities.document.as_deref(), Some("Calendar guide"));
        });
    }

    #[test]
    fn environment_notice_requires_a_configured_connector() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            for (environment, url, shown) in [
                (true, "https://example.test/mcp", true),
                (false, "https://example.test/mcp", false),
                (true, "", false),
            ] {
                app.capabilities.environment = environment;
                app.capabilities.url = url.into();
                let labels = crate::interaction_tests::element_texts(connectors(&app));
                assert_eq!(labels.iter().any(|line| line.contains("MERCURY_MCP_URL")), shown, "{labels:?}");
            }
        });
    }

    #[test]
    fn discovery_requires_the_visible_connector_to_match_saved_settings() {
        let mut state = State { url:"https://example.test/new".into(), saved_url:"https://example.test/old".into(), ..Default::default() };
        assert!(!can_discover(&state));
        state.url.clone_from(&state.saved_url);
        state.token = "replacement".into();
        assert!(!can_discover(&state));
        state.token.clear();
        assert!(can_discover(&state));
    }

    #[test]
    fn plugin_settings_form_validates_saves_and_clears_secrets() {
        use mercury_engine::plugins::{Field, SecretState, config, secret_states};

        // Cover every placeholder state branch.
        let secret_field = Field { key: "api_key".into(), kind: "str".into(), description: String::new(), default: String::new(), secret: true };
        let plain_field = Field { key: "retries".into(), kind: "int".into(), description: String::new(), default: "3".into(), secret: false };
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Saved), true), "will clear on save");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Unreadable), false), "saved (unreadable) · paste to replace");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Saved), false), "saved · paste to replace");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Unset), false), "str");
        assert_eq!(plugin_field_placeholder(&plain_field, None, true), "3");

        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let profile = app.library.as_ref().unwrap().create_profile("work").unwrap();
            app.library = Some(mercury_library::Library::open(&profile.path).unwrap());
            let root = app.library.as_ref().unwrap().root().to_owned();
            std::fs::write(root.join(".sealed-in-tests"), "").unwrap();
            let package = root.join("plugins").join("kit");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(
                package.join("plugin.json"),
                r#"{"name":"kit","extensions":{"com.nousresearch.hermes":{"config_schema":{"api_key":{"type":"str","secret":true},"tags":{"type":"list"},"retries":{"type":"int","default":2}}}}}"#,
            ).unwrap();

            // Open loads defaults and keeps secrets blank.
            let _ = update(&mut app, Action::PluginOpen("kit".into()));
            assert_eq!(app.capabilities.plugin_detail.as_deref(), Some("kit"));
            assert_eq!(app.capabilities.plugin_form["retries"], "2");
            assert_eq!(app.capabilities.plugin_form["api_key"], "");

            // Invalid list edit fails before saving.
            let _ = update(&mut app, Action::PluginField("tags".into(), "[broken".into()));
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert!(app.capabilities.error.as_deref().is_some_and(|e| e.contains("tags")));
            assert!(!root.join("plugin-data/kit/config.json").exists());

            // Valid typed values + secret save cleanly, clearing secret input buffer.
            let _ = update(&mut app, Action::PluginField("tags".into(), r#"["a"]"#.into()));
            let _ = update(&mut app, Action::PluginField("api_key".into(), "s3cr3t".into()));
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert!(app.capabilities.error.is_none());
            assert_eq!(app.capabilities.plugin_form["api_key"], "");
            assert_eq!(config(&root, "kit")["tags"], json!(["a"]));
            assert_eq!(config(&root, "kit")["retries"], json!(2));
            assert_eq!(secret_states(&root, "kit")["api_key"], SecretState::Saved);

            // Toggle Clear on, then Undo off; typing cancels Clear; Clear + Save removes secret.
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert!(app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert!(!app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            let _ = update(&mut app, Action::PluginField("api_key".into(), "new".into()));
            assert!(!app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert_eq!(app.capabilities.plugin_form["api_key"], "");
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert_eq!(secret_states(&root, "kit")["api_key"], SecretState::Unset);

            // Close resets detail, form, and pending clears.
            let _ = update(&mut app, Action::PluginClose);
            assert!(app.capabilities.plugin_detail.is_none());
            assert!(app.capabilities.plugin_form.is_empty());
            assert!(app.capabilities.plugin_clear_secrets.is_empty());
        });
    }
}

#[cfg(all(test, feature = "warlock"))]
mod warlock_tests {
    use super::*;

    #[test]
    fn controls_apply_only_their_field_to_current_profile_settings() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let _ = open(&mut app);
            let bundle = root.join("warlock-bundle");
            let presets = root.join("allowed-consumers.json");
            let executable = root.join("warlock-mcp");
            let externally_saved = ProfileSettings::update_warlock(&root, |config| {
                config.bundle = Some(root.join("old-bundle"));
                config.consumer_presets = Some(presets.clone());
                config.mcp_executable = Some(executable.clone());
                config.embedding_endpoint = Some("http://127.0.0.1:8000/v1".into());
            }).unwrap();
            assert_ne!(app.profile_settings.saved.warlock, externally_saved.warlock);

            let _ = update(&mut app, Action::WarlockEnable(true));
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().enabled);
            let _ = update(&mut app, Action::WarlockUseMcp(true));
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().use_mcp);
            let _ = update(&mut app, Action::WarlockBundle(format!(" {} ", bundle.display())));
            let _ = update(&mut app, Action::WarlockSaveBundle);
            let saved = ProfileSettings::load(&root).unwrap().warlock.unwrap();
            assert_eq!(saved.bundle, Some(bundle));
            assert_eq!(saved.consumer_presets, Some(presets));
            assert_eq!(saved.mcp_executable, Some(executable));
            assert_eq!(saved.embedding_endpoint.as_deref(), Some("http://127.0.0.1:8000/v1"));
            assert_eq!(app.profile_settings.saved.warlock, Some(saved));

            let _ = update(&mut app, Action::WarlockBundle(String::new()));
            let _ = update(&mut app, Action::WarlockSaveBundle);
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().bundle.is_none());
            let _ = update(&mut app, Action::WarlockManual);
            assert!(app.capabilities.warlock_manual);
            let _ = update(&mut app, Action::WarlockManual);
            assert!(!app.capabilities.warlock_manual);
        });
    }
}
