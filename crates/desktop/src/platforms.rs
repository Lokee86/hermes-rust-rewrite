//! Messaging platform catalog (hermes_cli/web_server_messaging.py + every
//! plugins/platforms/*/plugin.yaml): name, description, required and optional
//! fields. Settings are kept per library; secret fields go to a 0600 file and
//! are never shown again. Native adapters run separately from this catalog.
use crate::i18n::tr;
use super::{credential_files, messaging::Message};
use crate::appearance::text;
use iced::{Alignment, Border, Color, Element, Fill, Padding, widget::{Space, button, column, container, row, rule, scrollable, text_input}};
use mercury_engine::secret;
use mercury_library::MessagingPackageStatus;
use iced::Task;
use std::sync::Arc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::{BTreeMap, BTreeSet}, path::{Path, PathBuf}, sync::LazyLock};

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Field { pub name: String, pub label: String, #[serde(default)] pub description: String, #[serde(default)] pub secret: bool, #[serde(default)] pub url: String, #[serde(default)] pub required: bool }
#[derive(Clone, Debug, Deserialize)]
pub(super) struct Platform {
    pub id: String,
    pub name: String,
    #[serde(default)] pub description: String,
    #[serde(default)] pub fields: Vec<Field>,
    // Informational rows retain old settings on disk without exposing setup controls.
    notice: Option<String>,
}

pub(super) static CATALOG: LazyLock<Vec<Platform>> = LazyLock::new(|| {
    let mut all: Vec<Platform> = serde_json::from_str(include_str!("../assets/messaging-platforms.json")).unwrap_or_default();
    all.retain(|p| p.id != "telegram"); // Telegram is the native live adapter.
    all
});

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved { enabled: BTreeSet<String>, values: BTreeMap<String, BTreeMap<String, String>> }

#[derive(Clone, Debug)]
pub(super) enum Action {
    Select(String), Field(String, String), Save, Toggle,
    PackageChecked(Arc<()>, Option<MessagingPackageStatus>),
}

enum Review {
    Checking(Arc<()>),
    Finished(Option<MessagingPackageStatus>),
}

#[derive(Default)]
pub(super) struct State {
    pub selected: Option<String>, saved: Saved, secrets: BTreeMap<String, BTreeSet<String>>,
    draft: BTreeMap<String, String>, dirty: bool, note: Option<Result<String, String>>, root: Option<PathBuf>,
    review: Option<Review>,
}

fn values_path(root: &Path) -> PathBuf { root.join("messaging-platforms.json") }
fn secrets_path(root: &Path) -> PathBuf { root.join("messaging-secrets.json") }

type Secrets = BTreeMap<String, BTreeMap<String, String>>;

fn read_json<T: Default + DeserializeOwned>(path: &Path) -> Result<T, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| crate::tr_format!(
            "{} is damaged, so nothing was saved. Move it out of the Mercury data folder and enter these settings again.", "{} 已损坏，未保存任何设置。请将其移出 Mercury 数据文件夹后重新输入设置。", "{} 已損壞，未儲存任何設定。請將其移出 Mercury 資料夾後重新輸入設定。",
            path.file_name().unwrap_or_default().to_string_lossy()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn write_json(path: &Path, data: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(data).map_err(|error| error.to_string())?;
    credential_files::replace(path, &bytes)
}

/// Protect legacy plaintext values while preserving ciphertext even when its key is unavailable.
fn seal_secrets(root: &Path, secrets: &mut Secrets) -> Result<bool, String> {
    let mut changed = false;
    for value in secrets.values_mut().flat_map(BTreeMap::values_mut).filter(|value| !secret::is_sealed(value)) {
        let sealed = secret::seal(root, value).map_err(|error| format!("{error:#}"))?;
        if secret::is_sealed(&sealed) {
            *value = sealed;
            changed = true;
        }
    }
    Ok(changed)
}

fn migrate_secrets(root: &Path) -> Result<Secrets, String> {
    let path = secrets_path(root);
    if read_json::<Secrets>(&path).is_ok_and(|saved| saved.values().flat_map(BTreeMap::values).any(|value| !secret::is_sealed(value))) {
        secret::prepare(root);
    }
    let _lock = credential_files::lock(&path)?;
    let mut secrets = read_json(&path)?;
    if seal_secrets(root, &mut secrets)? {
        write_json(&path, &secrets)?;
    }
    Ok(secrets)
}

impl State {
    pub fn load(&mut self, root: &Path) {
        self.review = None;
        self.root = Some(root.to_owned());
        self.saved = read_json(&values_path(root)).unwrap_or_default();
        let secrets = migrate_secrets(root).or_else(|_| read_json(&secrets_path(root))).unwrap_or_default();
        self.secrets = secrets.into_iter().map(|(p, m)| (p, m.into_keys().collect())).collect();
    }
    fn platform(&self) -> Option<&'static Platform> { let id = self.selected.as_deref()?; CATALOG.iter().find(|p| p.id == id) }
    /// Every required field has a saved value (or a saved secret).
    pub fn configured(&self, platform: &Platform) -> bool {
        platform.notice.is_none() && platform.fields.iter().filter(|f| f.required).all(|f| self.has_value(&platform.id, f))
    }
    fn has_value(&self, platform: &str, field: &Field) -> bool {
        if field.secret { self.secrets.get(platform).is_some_and(|s| s.contains(&field.name)) }
        else { self.saved.values.get(platform).and_then(|m| m.get(&field.name)).is_some_and(|v| !v.trim().is_empty()) }
    }
    fn placeholder<'a>(&self, platform: &str, field: &'a Field) -> &'a str {
        if field.secret && self.has_value(platform, field) { tr("Saved · paste to replace") } else { tr(&field.label) }
    }
    fn enabled(&self, platform: &Platform) -> bool {
        platform.notice.is_none() && self.saved.enabled.contains(&platform.id)
    }
    fn persist(&mut self, enabled: Option<bool>) -> Result<(), String> {
        let Some(root) = self.root.as_deref() else { return Err(tr("The chat library is unavailable.").into()) };
        let Some(platform) = self.platform() else { return Ok(()) };
        let path = secrets_path(root);
        if platform.fields.iter().any(|field| field.secret && self.draft.get(&field.name).is_some_and(|value| !value.trim().is_empty())) {
            secret::prepare(root);
        }
        let _lock = credential_files::lock(&path)?;
        let mut secrets: Secrets = read_json(&path)?;
        let mut saved: Saved = read_json(&values_path(root))?;
        let mut added_secret = false;
        for field in &platform.fields {
            let Some(value) = self.draft.get(&field.name) else { continue };
            if field.secret {
                if !value.trim().is_empty() {
                    secrets.entry(platform.id.clone()).or_default().insert(field.name.clone(), value.trim().to_owned());
                    added_secret = true;
                }
            } else {
                saved.values.entry(platform.id.clone()).or_default().insert(field.name.clone(), value.trim().to_owned());
            }
        }
        if let Some(on) = enabled {
            if on { saved.enabled.insert(platform.id.clone()); } else { saved.enabled.remove(&platform.id); }
        }
        if seal_secrets(root, &mut secrets)? || added_secret {
            write_json(&path, &secrets)?;
        }
        write_json(&values_path(root), &saved)?;
        self.saved = saved;
        self.secrets = secrets.into_iter().map(|(p, m)| (p, m.into_keys().collect())).collect();
        self.draft.clear(); self.dirty = false;
        Ok(())
    }
    pub fn deselect(&mut self) {
        self.selected = None;
        self.review = None;
        self.draft.clear();
        self.dirty = false;
        self.note = None;
    }

    pub fn check_package(&mut self) -> Task<Message> {
        let Some(key) = self.platform().and_then(|p| MessagingPackageStatus::package_key(&p.id)) else {
            return Task::none();
        };
        let Some(root) = self.root.clone() else {
            self.review = Some(Review::Finished(None));
            return Task::none();
        };
        // A fresh token also distinguishes two visits to the same row after
        // switching profiles. Results carry no path or installation data.
        let request = Arc::new(());
        self.review = Some(Review::Checking(request.clone()));
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || MessagingPackageStatus::inspect(&root, key))
                    .await.ok().flatten()
            },
            move |status| Message::Platform(Action::PackageChecked(request.clone(), status)),
        )
    }

    pub fn update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Select(id) => {
                if self.selected.as_ref() == Some(&id) && matches!(self.review, Some(Review::Checking(_))) {
                    return Task::none();
                }
                self.deselect();
                self.selected = Some(id);
                return self.check_package();
            }
            Action::PackageChecked(request, status) => {
                if matches!(&self.review, Some(Review::Checking(active)) if Arc::ptr_eq(active, &request)) {
                    self.review = Some(Review::Finished(status));
                }
            }
            _ if self.platform().is_some_and(|p| p.notice.is_some()) => return Task::none(),
            Action::Field(name, value) => { self.draft.insert(name, value); self.dirty = true; self.note = None; }
            Action::Save => self.note = Some(self.persist(None).map(|_| tr("Saved.").into())),
            Action::Toggle => self.toggle(),
        }
        Task::none()
    }

    fn toggle(&mut self) {
        let Some(platform) = self.platform() else { return };
        if self.dirty && let Err(e) = self.persist(None) { self.note = Some(Err(e)); return; }
        if !self.configured(platform) { self.note = Some(Err(tr("Fill in the required fields first.").into())); return; }
        let on = !self.saved.enabled.contains(&platform.id);
        self.note = Some(self.persist(Some(on)).map(|_| if on { tr("Settings saved. This channel needs a running adapter before it can reply.").into() } else { tr("Disabled.").into() }));
    }
}

impl Review {
    fn label(&self) -> &'static str {
        use MessagingPackageStatus::*;
        match self {
            Self::Checking(_) => tr("Checking package…"),
            Self::Finished(None) => tr("Could not check this profile’s package."),
            Self::Finished(Some(CatalogError | AmbiguousCatalog)) => tr("Cannot verify the catalog. Refresh it before reviewing this package."),
            Self::Finished(Some(Unavailable)) => tr("Package unavailable in this profile’s catalog."),
            Self::Finished(Some(IndexError | DuplicateInstall)) => tr("Cannot verify the installed package. Check this profile’s plugin index."),
            Self::Finished(Some(Missing)) => tr("Package not installed in this profile."),
            Self::Finished(Some(Unverified)) => tr("Check the package source, installed files and profile policy."),
            Self::Finished(Some(Enabled)) => tr("Package enabled. Messaging remains inactive."),
            Self::Finished(Some(Disabled)) => tr("Package installed and disabled. Messaging remains inactive."),
        }
    }
}

fn status_label(state: &State, platform: &'static Platform) -> &'static str {
    if let Some(label) = &platform.notice { return tr(label); }
    if state.enabled(platform) { tr("Enabled · not run here") } else if state.configured(platform) { tr("Ready") } else { tr("Needs setup") }
}

/// Rail rows for every catalog platform matching the search.
pub(super) fn rail_rows<'a>(state: &'a State, query: &str, p: super::ui::Palette) -> Vec<Element<'a, Message>> {
    let query = query.trim().to_lowercase();
    CATALOG.iter().filter(|pl| query.is_empty() || pl.name.to_lowercase().contains(&query)
        || tr(&pl.name).to_lowercase().contains(&query) || pl.id.contains(&query)).map(|platform| {
        let selected = state.selected.as_deref() == Some(platform.id.as_str());
        let initial = platform.name.chars().next().unwrap_or('?').to_uppercase().to_string();
        let tile = container(text(initial).size(11).font(super::ui::medium()).color(p.muted)).width(20).height(20).center_x(20).center_y(20)
            .style(move |_| super::ui::panel(p.ink(0.08), 5.0, None));
        rail_row(tile.into(), tr(&platform.name), state.enabled(platform), selected, Message::Platform(Action::Select(platform.id.clone())), p)
    }).collect()
}

/// A connection row (page-sidebar-row): 40px, its tile, the name, and a 7px dot that is green
/// once the connection is on; the open one takes the selection fill and the medium weight.
pub(super) fn rail_row<'a>(tile: Element<'a, Message>, name: &str, on: bool, selected: bool, message: Message, p: super::ui::Palette) -> Element<'a, Message> {
    let dark = p.background.r + p.background.g + p.background.b < 1.5;
    let dot = if on { super::portal_shell::roles::online(dark) } else { p.ink(0.28) };
    let ink = if selected { p.foreground } else { p.ink(0.78) };
    button(container(row![tile,
        text(name.to_owned()).size(13).font(if selected { super::ui::medium() } else { crate::appearance::font() }).color(ink).width(Fill),
        container(Space::new().width(7).height(7)).style(move |_| super::ui::panel(dot, 4.0, None))].spacing(10).align_y(Alignment::Center)).center_y(Fill))
        .on_press(message).height(40).padding([0, 10]).width(Fill)
        .style(move |_, status| button::Style { background: (selected || status == button::Status::Hovered).then(|| p.ink(if selected { 0.06 } else { 0.03 }).into()),
            text_color: ink, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }).into()
}

/// The setup form for the selected platform, as the original's platform card.
pub(super) fn detail<'a>(state: &'a State, dark: bool) -> Element<'a, Message> {
    let p = super::ui::palette(dark);
    let Some(platform) = state.platform() else { return Space::new().into() };
    let chip = |label: &'static str| container(text(label).size(11).color(p.muted)).padding([3, 7]).style(move |_| super::ui::panel(p.card, 6.0, None));
    let heading = |label: &'static str| text(label).size(11).font(super::ui::medium()).color(p.muted);
    let mut body = column![
        row![text(tr(&platform.name)).size(15).font(super::ui::medium()), chip(status_label(state, platform))].spacing(10).align_y(Alignment::Center),
        text(tr(&platform.description)).size(12).color(p.muted),
    ].spacing(14);
    if platform.notice.is_some() {
        if let Some(review) = &state.review {
            body = body.push(text(review.label()).size(13).color(p.foreground));
            if matches!(review, Review::Finished(_)) {
                body = body.push(button(text(tr("Check package again")).size(12))
                    .style(button::text).on_press(Message::Platform(Action::Select(platform.id.clone()))));
            }
        }
        return scrollable(container(body).padding(20).max_width(720).width(Fill)).height(Fill).into();
    }
    if let Some(guide) = platform.fields.iter().find(|f| !f.url.is_empty()) {
        body = body.push(heading(tr("GET YOUR CREDENTIALS"))).push(button(row![text(tr("Open setup guide")).size(12), super::ui::icon("link-external", 11, p.muted)].spacing(6))
            .padding(0).style(button::text).on_press(Message::OpenLink(guide.url.clone())));
    }
    for (title, required) in [(tr("REQUIRED"), true), (tr("OPTIONAL"), false)] {
        let fields: Vec<&Field> = platform.fields.iter().filter(|f| f.required == required).collect();
        if fields.is_empty() { continue; }
        body = body.push(heading(title));
        for field in fields {
            let saved = state.saved.values.get(&platform.id).and_then(|m| m.get(&field.name)).cloned().unwrap_or_default();
            let value = state.draft.get(&field.name).cloned().unwrap_or(if field.secret { String::new() } else { saved });
            let placeholder = state.placeholder(&platform.id, field);
            let name = field.name.clone();
            let mut input = text_input(placeholder, &value).size(13).padding([7, 10]).on_input(move |v| Message::Platform(Action::Field(name.clone(), v)));
            if field.secret { input = input.secure(true); }
            let mut block = column![text(tr(&field.label)).size(13)].spacing(5);
            if !field.description.is_empty() && field.description != field.label { block = block.push(text(tr(&field.description)).size(12).color(p.muted)); }
            body = body.push(block.push(input));
        }
    }
    body = body.push(text(tr("Saving these settings does not start the channel. Run its adapter separately to receive messages.")).size(12).color(p.muted));
    if let Some(note) = &state.note {
        body = body.push(text(match note { Ok(s) | Err(s) => s.as_str() }).size(12).color(if note.is_ok() { p.muted } else { Color::from_rgb8(232, 98, 98) }));
    }
    let enabled = state.enabled(platform);
    let actions = row![text(status_label(state, platform)).size(12).color(p.muted), Space::new().width(Fill),
        button(text(tr("Save changes")).size(12)).padding([7, 12]).on_press_maybe(state.dirty.then_some(Message::Platform(Action::Save))),
        button(text(if enabled { tr("Disable") } else { tr("Enable") }).size(12)).padding([7, 12]).on_press(Message::Platform(Action::Toggle))].spacing(10).align_y(Alignment::Center);
    column![
        scrollable(container(body).padding(Padding { top: 16.0, right: 24.0, bottom: 24.0, left: 24.0 }).max_width(720).width(Fill)).height(Fill),
        rule::horizontal(1), container(actions).padding([12, 20]),
    ].height(Fill).width(Fill).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn result(task: Task<Message>) -> Action {
        use iced::futures::StreamExt;
        let mut actions = iced_runtime::task::into_stream(task).expect("a package check");
        let Some(iced_runtime::Action::Output(Message::Platform(action))) = actions.next().await else {
            panic!("expected package evidence");
        };
        action
    }

    #[tokio::test]
    async fn selecting_a_package_during_startup_keeps_both_loading_tasks() {
        use iced::futures::StreamExt;
        let home = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(home.path()).unwrap();
        let mut messaging = crate::messaging::Messaging::default();
        let select = Message::Platform(Action::Select("weixin".into()));
        let (task, _) = messaging.update(select.clone(), Some(library.clone()), None);
        let (repeated, _) = messaging.update(select, Some(library.clone()), None);
        assert_eq!(repeated.units(), 0, "selecting the pending row must not schedule a second lookup");
        let mut stream = iced_runtime::task::into_stream(task).unwrap();
        let mut loaded = false;
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                loaded |= matches!(message, Message::Loaded(_, Ok(_)));
                let _ = messaging.update(message, Some(library.clone()), None);
            }
        }
        assert!(loaded, "selecting an entry must not drop the Telegram settings load");
        assert!(matches!(messaging.platforms.review, Some(Review::Finished(Some(MessagingPackageStatus::Missing)))));

        let (reload, _) = messaging.update(Message::Reload, Some(library.clone()), None);
        assert_eq!(reload.units(), 2, "reload must refresh Telegram and the selected package");
        assert!(matches!(messaging.platforms.review, Some(Review::Checking(_))));
        let _ = messaging.update(Message::SelectTelegram, Some(library.clone()), None);
        assert!(messaging.platforms.selected.is_none());
        assert!(messaging.platforms.review.is_none());
        let mut stream = iced_runtime::task::into_stream(reload).unwrap();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                let _ = messaging.update(message, Some(library.clone()), None);
            }
        }
        assert!(messaging.platforms.review.is_none(), "a late result must not reopen the row");
    }

    #[tokio::test]
    async fn catalog_rows_check_only_the_selected_profile_without_connecting() {
        let home = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state.load(home.path());
        for id in ["feishu", "weixin", "qqbot"] {
            let task = state.update(Action::Select(id.into()));
            assert!(matches!(state.review, Some(Review::Checking(_))));
            let _ = state.update(result(task).await);
            let texts = crate::interaction_tests::element_texts(detail(&state, false).map(crate::Message::Messaging));
            assert!(texts.iter().any(|text| text == "Package not installed in this profile."), "{id}");
            assert!(texts.iter().any(|text| text == "Check package again"));
            assert!(!texts.iter().any(|text| matches!(text.as_str(), "Save changes" | "Enable" | "Disable")));
            assert!(!state.enabled(state.platform().unwrap()));
        }
        assert!(!home.path().join("plugins").exists());
        assert!(!values_path(home.path()).exists());
        assert!(!secrets_path(home.path()).exists());
        for id in ["dingtalk", "wecom", "yuanbao", "discord"] {
            let task = state.update(Action::Select(id.into()));
            assert!(iced_runtime::task::into_stream(task).is_none());
            assert!(state.review.is_none());
        }
    }

    #[tokio::test]
    async fn a_late_package_check_cannot_replace_a_new_profile_or_selection() {
        let first = tempfile::tempdir().unwrap();
        let next = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state.load(first.path());
        let old = state.update(Action::Select("feishu".into()));
        std::fs::create_dir(next.path().join("plugins")).unwrap();
        std::fs::write(next.path().join("plugins/installed.json"), "private-broken-index").unwrap();
        state.load(next.path());
        let current = state.check_package();
        let _ = state.update(result(old).await);
        assert!(matches!(state.review, Some(Review::Checking(_))));
        let _ = state.update(result(current).await);
        assert!(matches!(state.review, Some(Review::Finished(Some(MessagingPackageStatus::IndexError)))));
        let texts = crate::interaction_tests::element_texts(detail(&state, true).map(crate::Message::Messaging));
        assert!(texts.iter().any(|s| s.contains("plugin index")));
        assert!(!texts.iter().any(|s| s.contains("private-broken-index")));

        let previous = state.update(Action::Select("weixin".into()));
        let fresh = state.update(Action::Select("qqbot".into()));
        let _ = state.update(result(previous).await);
        assert!(matches!(state.review, Some(Review::Checking(_))));
        state.deselect();
        let _ = state.update(result(fresh).await);
        assert!(state.review.is_none());
    }

    #[test]
    fn an_enabled_package_never_marks_messaging_as_live() {
        let mut state = State::default();
        for (status, expected) in [(MessagingPackageStatus::Enabled, "Package enabled."),
                                   (MessagingPackageStatus::Disabled, "Package installed and disabled.")] {
            let _ = state.update(Action::Select("feishu".into()));
            state.review = Some(Review::Finished(Some(status)));
            let texts = crate::interaction_tests::element_texts(detail(&state, false).map(crate::Message::Messaging));
            assert!(texts.contains(&format!("{expected} Messaging remains inactive.")));
            assert!(!state.enabled(state.platform().unwrap()));
            assert!(!state.configured(state.platform().unwrap()));
        }
    }

    #[test]
    fn startup_reads_secrets_after_a_concurrent_replacement() {
        use std::{sync::mpsc, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let path = secrets_path(dir.path());
        write_json(&path, &serde_json::json!({"discord": {"DISCORD_BOT_TOKEN": "legacy"}})).unwrap();
        let guard = credential_files::lock(&path).unwrap();

        let (started, starting) = mpsc::channel();
        let (finished, loaded) = mpsc::channel();
        let root = dir.path().to_owned();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            let mut state = State::default();
            state.load(&root);
            let _ = finished.send(state.secrets);
        });
        starting.recv().unwrap();
        assert_eq!(loaded.recv_timeout(Duration::from_millis(75)), Err(mpsc::RecvTimeoutError::Timeout));
        write_json(&path, &serde_json::json!({"slack": {"SLACK_BOT_TOKEN": "replacement"}})).unwrap();
        drop(guard);

        let secrets = loaded.recv_timeout(Duration::from_secs(2)).unwrap();
        thread.join().unwrap();
        assert!(!secrets.contains_key("discord"));
        assert!(secrets["slack"].contains("SLACK_BOT_TOKEN"));
    }

    #[test]
    fn a_damaged_settings_file_is_named_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(values_path(dir.path()), b"{").unwrap();
        let mut state = State::default();
        state.load(dir.path());
        let _ = state.update(Action::Select("discord".into()));
        let _ = state.update(Action::Save);
        let error = state.note.clone().unwrap().unwrap_err();
        assert!(error.contains("messaging-platforms.json is damaged"), "{error}");
        assert_eq!(std::fs::read(values_path(dir.path())).unwrap(), b"{");
    }

    #[test]
    fn chinese_channel_search_preserves_platform_ids_and_availability() {
        use crate::i18n::{Language, activate};
        let state = State::default();
        let wecom = CATALOG.iter().find(|p| p.id == "wecom").unwrap();
        let weixin = CATALOG.iter().find(|p| p.id == "weixin").unwrap();
        for (language, query) in [(Language::Simplified, "企业微信"), (Language::Traditional, "企業微信")] {
            activate(Some(language));
            assert_eq!(rail_rows(&state, query, super::super::ui::palette(false)).len(), 1);
            assert_eq!(tr(&wecom.name), query);
            for platform in [wecom, weixin] {
                assert_ne!(status_label(&state, platform), platform.notice.as_deref().unwrap());
                assert!(!state.enabled(platform));
            }
        }
        activate(None);
    }

    #[test]
    fn chinese_channel_fields_mark_only_saved_secrets_and_show_distinct_help_once() {
        use crate::i18n::{Language, activate};
        activate(Some(Language::Simplified));
        let mut state = State::default();
        for query in [" sms ", "短信", "SMS (Twilio)"] {
            assert_eq!(rail_rows(&state, query, crate::ui::palette(false)).len(), 1);
        }
        let _ = state.update(Action::Select("sms".into()));
        let sms = state.platform().unwrap();
        let token = sms.fields.iter().find(|f| f.name == "TWILIO_AUTH_TOKEN").unwrap();
        let account = sms.fields.iter().find(|f| f.name == "TWILIO_ACCOUNT_SID").unwrap();
        assert_eq!(state.placeholder("sms", token), "Twilio 身份验证令牌");
        state.secrets.entry("sms".into()).or_default().insert(token.name.clone());
        state.saved.values.entry("sms".into()).or_default().insert(account.name.clone(), "abc".into());
        assert_eq!(state.placeholder("sms", token), "已保存 · 粘贴以替换");
        assert_eq!(state.placeholder("sms", account), "Twilio 账户 SID");
        let labels = crate::interaction_tests::element_texts(detail(&state, false).map(crate::Message::Messaging));
        assert_eq!(labels.iter().filter(|s| *s == "Twilio 账户 SID").count(), 1);
        assert!(labels.iter().any(|s| s == "Twilio 电话号码（支持短信，E.164 格式）"));
        activate(None);
    }

    #[test]
    fn migration_notices_ignore_saved_connections_and_leave_existing_settings_intact() {
        let dir = tempfile::tempdir().unwrap();
        let values = values_path(dir.path());
        let secrets = secrets_path(dir.path());
        let mut state = State::default();
        for (ids, label) in [
            (["feishu", "weixin", "qqbot"], "Catalog package only"),
            (["dingtalk", "wecom", "yuanbao"], "Unsupported Labs integration"),
        ] {
            for id in ids {
                write_json(&values, &serde_json::json!({"enabled":[id],"values":{(id):{"old":"keep"}}})).unwrap();
                state.load(dir.path());
                let _ = state.update(Action::Select(id.into()));
                let platform = state.platform().unwrap();
                assert_eq!(rail_rows(&state, id, crate::ui::palette(false)).len(), 1);
                let texts = crate::interaction_tests::element_texts(detail(&state, false).map(crate::Message::Messaging));
                assert!(texts.iter().any(|text| text == label));
                assert!(!texts.iter().any(|text| matches!(text.as_str(), "Save changes" | "Enable" | "Disable")));
                assert!(platform.fields.is_empty());
                assert_eq!(status_label(&state, platform), label);
                assert!(!state.enabled(platform));
                assert!(!state.configured(platform));
                let before = std::fs::read(&values).unwrap();
                let _ = state.update(Action::Field("old".into(), "replace".into()));
                let _ = state.update(Action::Save);
                let _ = state.update(Action::Toggle);
                assert!(state.draft.is_empty() && !state.dirty && state.note.is_none());
                assert_eq!(std::fs::read(&values).unwrap(), before);
                assert!(!secrets.exists());
            }
        }
    }

    #[test]
    fn catalog_lists_the_mercury_platforms_and_saves_privately() {
        assert!(CATALOG.len() >= 25 && CATALOG.iter().any(|p| p.id == "discord") && CATALOG.iter().any(|p| p.id == "slack"));
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default(); state.load(dir.path());
        let _ = state.update(Action::Select("discord".into()));
        let _ = state.update(Action::Toggle);
        let discord = state.platform().unwrap();
        assert!(!state.enabled(discord), "cannot enable without the required token");
        assert_eq!(status_label(&state, discord), "Needs setup");
        let _ = state.update(Action::Field("DISCORD_BOT_TOKEN".into(), "secret-token".into()));
        let _ = state.update(Action::Toggle);
        assert!(state.enabled(discord));
        assert_eq!(status_label(&state, discord), "Enabled · not run here");
        assert!(!std::fs::read_to_string(dir.path().join("messaging-platforms.json")).unwrap().contains("secret-token"));
        let mut reopened = State::default(); reopened.load(dir.path());
        assert!(reopened.enabled(discord) && reopened.configured(discord));
        let _ = reopened.update(Action::Select("discord".into()));
        let _ = reopened.update(Action::Toggle);
        assert_eq!(status_label(&reopened, discord), "Ready");
    }
}
