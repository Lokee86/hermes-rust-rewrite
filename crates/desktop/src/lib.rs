//! Native Mercury client. Execution and durable transcripts belong to the engine.
mod i18n;
use i18n::tr;
pub(crate) use i18n::tr_format;
mod ui;
mod session_catalog;
#[cfg(feature = "ui-test")]
#[path = "../tests/desktop_journey/probe.rs"]
mod journey;
mod session_order;
use command_center::archive_undo;
mod motion;
mod free_tier;
mod wayland;
mod window_frame;
mod chat_scroll;
mod sync;
mod hud_native;
mod files;
mod accessibility;
mod focus_order;
mod project_folder;
mod imports;
#[cfg(target_os = "macos")]
mod picker;
#[cfg(not(target_os = "macos"))]
#[path="picker_portable.rs"] mod picker;
mod git;
mod welcome;
mod settings;
mod models;
mod reasoning;
mod voice;
mod terminal;
mod artifacts;
mod statusbar;
mod appearance;
mod color_picker;
mod tabs;
mod attachments;
mod commands;
mod shortcuts;
mod window_keys;
mod vault;
mod backdrop;
mod command_center;
mod profile_settings;
mod notifications;
mod billing;
mod billing_plugin;
mod capabilities;
mod window_bounds;
mod scheduled;
mod local_gateway;
mod checkpoint_ui;
mod messaging;
mod backup;
mod project_discovery;
mod date_groups;
mod bots;
mod shell_art;
mod portal_shell;
mod connections;
mod gateway_registry;
mod tls_trust;
mod tls_prompt;
mod credential_files;
mod onboarding;
mod tray;
mod agent_prefs;
mod starter;
mod usage_stats;
mod usage_frames;
mod slash;
mod platforms;
mod webview;
mod plugin_pages;
mod updates;
mod machine_versions;
mod remote;
mod stream_pacing;
mod reply_pause;
mod settings_hold;
mod chat_view;
mod tool_summary;
mod ssh_tunnel;
#[cfg(test)]
mod interaction_tests;
#[cfg(test)]
mod hud_navigation_tests;
#[cfg(test)]
mod focus_order_tests;
#[cfg(test)]
mod ui_performance;
#[cfg(test)]
mod screens;
#[cfg(test)]
mod partial_redraw_tests;
#[cfg(test)]
mod plan_allowance_tests;
mod hud;
mod accounts;
mod webhooks;
mod profiles;
mod starmap;
mod quick_entry;
mod overlays;
mod routines;
mod pets;
mod routine_chats;
mod gateway_oauth;
mod bot_screen;
mod teams;
mod handoff_ipc;
mod recovery;
#[cfg(target_os = "macos")] mod macos_uri;
static HANDOFF_PRIMARY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

use mercury_engine::{CancellationToken, Config, Entry, History, ProviderKind, Session, ToolCall, portal};
use mercury_library::{ArchiveFilter, Library, Project, SessionQuery, SessionSource, SessionSummary};
use iced::{Element, Subscription, Task, Theme, keyboard, widget::{self, markdown, text_editor}};
use serde::{Deserialize, Serialize};
use std::{fmt, ops::Range, path::{Path, PathBuf}, sync::Arc};

const SCROLL_ID: &str = "conversation";
const COMPOSER_ID: &str = "composer";
/// Sidebar › Cron jobs section state.
#[derive(Default)]
struct CronSidebar { open: bool, visible: usize, hover: Option<String>, peek: Option<String>, menu: Option<String> }
#[derive(Debug, Clone)]
enum CronUi { Toggle, More, Hover(Option<String>), Peek(String), Menu(String), Trigger(String), Pause(String, bool), Manage(String), Delete(String) }
/// Quick Entry handles Escape in its input so IME cancellation keeps the draft.
fn quick_entry_window_event(event: iced::Event, _status: iced::event::Status, id: iced::window::Id) -> Option<Message> {
    match event {
        iced::Event::Window(iced::window::Event::Unfocused) => Some(Message::QuickEntry(quick_entry::Action::Unfocused(id))),
        _ => None,
    }
}
/// Only the first desktop process owns the recovery records: a secondary window and a handoff
/// client must neither report a crash nor consume the primary's notice.
fn owns_recovery(primary: bool, secondary: bool) -> bool { primary && !secondary }
fn secondary_session() -> Option<String> {
    let mut args = std::env::args();
    while let Some(arg) = args.next() { if arg == "--open-session" { return args.next().filter(|id| !id.is_empty() && id.len() < 200 && !id.starts_with('-')); } }
    None
}
/// The remote scope a chat opened in a new window belongs to. A gateway only resumes a project,
/// bot or group chat in its own scope, so the child window must start there, not in General.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct WindowScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    roster: Option<mercury_library::RosterAudience>,
}
impl WindowScope {
    /// The child window's arguments for opening `id` here.
    fn args(&self, id: &str) -> Vec<String> {
        let mut args = vec!["--open-session".to_owned(), id.to_owned()];
        if *self != Self::default() { args.extend(["--open-scope".to_owned(), serde_json::to_string(self).unwrap_or_default()]); }
        args
    }
    fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--open-scope" { return args.next().and_then(|value| serde_json::from_str(&value).ok()).unwrap_or_default(); }
        }
        Self::default()
    }
}
/// Separates a group-chat turn's visible text, the replying bot and its private instruction.
const GROUP_MARK: char = '\u{2063}';
/// (what the user typed, the bot replying) for a group-chat turn; plain turns pass through.
fn group_prompt(prompt: &str) -> (&str, Option<&str>) {
    let mut parts = prompt.splitn(3, GROUP_MARK);
    let visible = parts.next().unwrap_or_default();
    match (parts.next(), parts.next()) { (Some(name), Some(_)) => (visible, Some(name)), _ => (prompt, None) }
}

/// Consume deployment-only configuration before workers can inherit it.
///
/// # Safety
/// Call at binary entry, before starting threads or registering plugins.
pub unsafe fn capture_launch_environment() {
    let gateway = std::env::args_os().nth(1).is_some_and(|arg| arg == "gateway");
    // SAFETY: the launcher calls this before starting any other thread.
    unsafe { mercury_gateway::capture_report_environment(gateway) };
}

/// The HUD band names itself; the app window carries the build label, so a development build can be
/// told apart from a release at a glance (the status bar can be hidden or crowded).
fn window_title(hud: Option<iced::window::Id>, id: iced::window::Id) -> String {
    if hud == Some(id) { "Mercury HUD".to_owned() } else { build_title().to_owned() }
}

#[cfg(test)]
#[test]
fn the_hud_window_names_itself_and_the_app_window_carries_the_build() {
    let hud = iced::window::Id::unique();
    let app = iced::window::Id::unique();
    assert_eq!(window_title(Some(hud), hud), "Mercury HUD");
    assert_eq!(window_title(Some(hud), app), build_title());
    assert_eq!(window_title(None, app), build_title());
}
/// The window title a build label makes, given the label this binary was compiled with.
fn title_for(version: Option<&str>) -> String {
    match version {
        Some(version) if !version.trim().is_empty() => format!("Mercury {}", version.trim()),
        _ => "Mercury".to_owned(),
    }
}

pub(crate) fn build_title() -> &'static str {
    static TITLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TITLE.get_or_init(|| title_for(option_env!("MERCURY_DESKTOP_VERSION")))
}

#[cfg(test)]
#[test]
fn a_build_label_names_the_window_and_a_blank_one_falls_back() {
    assert_eq!(title_for(None), "Mercury");
    assert_eq!(title_for(Some("")), "Mercury", "an empty label is no label");
    assert_eq!(title_for(Some("   ")), "Mercury", "nor is a blank one");
    assert_eq!(title_for(Some(" 1.2.3 ")), "Mercury 1.2.3", "the label is trimmed");
    assert_eq!(build_title(), title_for(option_env!("MERCURY_DESKTOP_VERSION")));
}

#[cfg(test)]
#[test]
fn toggling_a_folder_folds_it_and_toggling_again_unfolds_it() {
    use crate::interaction_tests::isolated_ui_test;

    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::ToggleFolder("fold".to_owned()));
        assert!(app.folded_folders.contains("fold"), "the first click folds");
        let _ = app.update(Message::ToggleFolder("fold".to_owned()));
        assert!(!app.folded_folders.contains("fold"), "the second click unfolds");
    });
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    mercury_gateway::register_model_providers()?;
    if let Some(code) = mercury_gateway::owner::dispatch_role() { std::process::exit(code); }
    // Owner processes must reach their entry point before Iced creates a window.
    let command = std::env::args_os().nth(1);
    let role = command.as_deref().and_then(std::ffi::OsStr::to_str);
    if matches!(role, Some("gateway" | "-h" | "--help" | "-V" | "--version")) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::INVALID_HANDLE_VALUE,
                System::Console::{
                    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
                },
            };
            // The GUI executable can start without a console. Preserve inherited pipes and files.
            let [missing_output, missing_error] = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|stream| {
                let handle = unsafe { GetStdHandle(stream) };
                [std::ptr::null_mut(), INVALID_HANDLE_VALUE].contains(&handle)
            });
            local_gateway::attach_cli_console(
                role, std::env::args_os().nth(2).as_deref(), [missing_output, missing_error],
                || unsafe { AttachConsole(ATTACH_PARENT_PROCESS); },
            );
        }
        if role != Some("gateway") {
            println!("Mercury {}", updates::current());
            if matches!(role, Some("-h" | "--help")) {
                let usage = mercury_engine::language::Language::detect().select("Usage: ", "用法：", "用法：");
                println!("{usage}mercury [mercury://…]\n       mercury gateway --help\n       mercury --version");
            }
            return Ok(());
        }
        let result = tokio::runtime::Runtime::new().map_err(anyhow::Error::from)
            .and_then(|runtime| runtime.block_on(mercury_gateway::owner::serve(std::env::args().skip(2))));
        if let Err(error) = result {
            if !mercury_gateway::owner::report_operator_error(&error) {
                let failure = mercury_engine::language::Language::detect().select("Gateway startup failed: ", "网关启动失败：", "閘道啟動失敗：");
                eprintln!("{failure}{error:#}");
            }
            std::process::exit(1);
        }
        return Ok(());
    }
    mercury_engine::environment::validate_provider()?;
    let root = tokio::runtime::Builder::new_current_thread().enable_all().build()?
        .block_on(mercury_gateway::owner::default_dir())?;
    let handoff_guard = handoff_ipc::acquire(&root);
    if handoff_guard.is_none() {
        if let Some(uri) = handoff_ipc::argument_link(std::env::args()) {
            if handoff_ipc::send(&root, &uri).is_ok() { return Ok(()); }
        }
    }
    HANDOFF_PRIMARY.store(handoff_guard.is_some(), std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    let _macos_url_handler = macos_uri::install();
    // A daemon: the app window plus the HUD band (its own window, as in Electron).
    iced::daemon(Mercury::new, Mercury::update_synced, Mercury::view_window)
        .title(|app: &Mercury, id: iced::window::Id| window_title(app.hud.window, id))
        .subscription(Mercury::subscription).theme(|app: &Mercury, _: iced::window::Id| ui::theme_for(app.dark))
        // Windows paint their own backgrounds, so the pet and wake pill can be see-through.
        .style(|app: &Mercury, _theme: &iced::Theme| iced::theme::Style { background_color: iced::Color::TRANSPARENT, text_color: ui::palette(app.dark).foreground })
        .font(include_bytes!("../assets/fonts/codicon.ttf").as_slice()).font(welcome::FONT_BYTES)
        .font(appearance::MONO_FONT_BYTES).font(appearance::UI_FONT_FILES[0]).font(appearance::UI_FONT_FILES[1]).font(appearance::UI_FONT_FILES[2]).font(appearance::UI_FONT_FILES[3]).default_font(appearance::UI_FONT).scale_factor(|app: &Mercury, _: iced::window::Id| app.appearance.preferences.ui_scale as f32 / 100.0)
        .run()?;
    Ok(())
}

fn window_settings(ui_scale: f32) -> iced::window::Settings {
    #[cfg(target_os = "macos")]
    let root = Session::default_dir().ok();
    #[cfg(not(target_os = "macos"))]
    let root: Option<std::path::PathBuf> = None;
    let (size, position) = window_bounds::initial(root.as_deref(), ui_scale);
    let settings = iced::window::Settings {
        size, min_size: Some(iced::Size::new(400.0, 620.0)),
        exit_on_close_request: false, position, ..Default::default()
    };
    #[cfg(feature = "ui-test")]
    let settings = if std::env::var_os("MERCURY_TEST_CAPTURE").is_some() {
        iced::window::Settings { position: iced::window::Position::Specific(iced::Point::new(-9000.0, -9000.0)), ..settings }
    } else { settings };
    #[cfg(target_os = "macos")]
    let settings = iced::window::Settings { platform_specific: iced::window::settings::PlatformSpecific {
        title_hidden: true, titlebar_transparent: true, fullsize_content_view: true,
    }, ..settings };
    // A Wayland compositor or X11 window manager matches this to the installed desktop entry
    // (packaging/linux), which gives the window its icon and its place in the taskbar.
    #[cfg(target_os = "linux")]
    let settings = iced::window::Settings { platform_specific: iced::window::settings::PlatformSpecific {
        application_id: "io.github.itsflownium.mercury".into(), ..Default::default()
    }, ..settings };
    // On Linux the window draws its own frame (window_frame.rs).
    let settings = iced::window::Settings { decorations: !window_frame::INTEGRATED, ..settings };
    settings
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen { Chat, Provider, Workspaces, Tools, Files, Git, Terminal, Import, Messaging, Artifacts, Cron, Bots, About, CommandCenter, Agents, Webhooks, Profiles, Starmap, Pets, PluginPage }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RightPane { Files, Review, Terminal }

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Preferences {
    base_url: String,
    model: String,
    #[serde(default, skip_serializing_if = "ProviderKind::is_auto")]
    kind: ProviderKind,
    /// The saved endpoint chosen for this URL. Two saved keys can share a URL, so the URL alone
    /// cannot say which one (and so which account is billed) to use after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            base_url: portal::INFERENCE.into(),
            model: portal::AUTO_MODEL.into(),
            kind: ProviderKind::Auto,
            endpoint: None,
            extra: Default::default(),
        }
    }
}

impl Preferences {
    fn update_at(path: &Path, edit: impl FnOnce(&mut Self)) -> Result<Self, String> {
        credential_files::update_json(path, |saved: &mut Self| {
            // Keys are saved separately in the sealed endpoint store.
            saved.extra.remove("api_key");
            edit(saved);
        })
    }
    fn path() -> Result<PathBuf, String> {
        Session::default_dir().map(|p| p.join("desktop-preferences.json")).map_err(|e| e.to_string())
    }
    fn endpoint_overridden() -> bool {
        mercury_engine::environment::var_os("MERCURY_BASE_URL").is_some()
            || mercury_engine::environment::var_os("MERCURY_PROVIDER_KIND").is_some()
    }
    fn load() -> Config {
        let mut config = Config::from_env();
        let explicit_endpoint = Self::endpoint_overridden();
        let explicit = explicit_endpoint || mercury_engine::environment::var_os("MERCURY_API_KEY").is_some()
            || std::env::var_os("OPENROUTER_API_KEY").is_some()
            || config.cliproxyapi.as_deref().is_some_and(|settings| settings.imported.is_some());
        if !explicit {
            config.base_url = portal::INFERENCE.into();
            config.model = mercury_engine::environment::var("MERCURY_MODEL").ok().flatten().unwrap_or_else(|| portal::AUTO_MODEL.into());
            config.api_key.clear();
        }
        if let Ok(path) = Self::path()
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(saved) = serde_json::from_slice::<Self>(&bytes) {
            if !explicit_endpoint {
                config.base_url = saved.base_url;
                config.kind = saved.kind;
            }
            if mercury_engine::environment::var_os("MERCURY_MODEL").is_none() { config.model = saved.model; }
            let env = Config::from_env();
            if config.base_url.trim_end_matches('/') != env.base_url.trim_end_matches('/')
                || config.kind != env.kind
            {
                config.api_key.clear();
                config.cliproxyapi = None;
            }
        }
        config
    }
    /// The saved endpoint the last session used, when its URL is still the one being loaded.
    fn endpoint() -> Option<String> {
        if Self::endpoint_overridden() { return None; }
        let saved: Self = serde_json::from_slice(&std::fs::read(Self::path().ok()?).ok()?).ok()?;
        saved.endpoint
    }
    fn save(config: &Config, endpoint: Option<&str>) -> Result<(), String> {
        let path = Self::path()?;
        Self::update_at(&path, |saved| {
            saved.base_url.clone_from(&config.base_url);
            saved.model.clone_from(&config.model);
            saved.kind = config.kind;
            saved.endpoint = endpoint.map(str::to_owned);
        })?;
        Ok(())
    }
}

/// A drag in the sidebar's pinned list: started on a row's grip, over a slot (above a pinned row,
/// or the strip under the last one), dropped there when the button comes up.
#[derive(Debug, Clone)]
enum PinDrag { Start(String), Over(PinSlot), Leave(PinSlot), Drop }

struct PinReorder {
    id: String,
    target: Option<PinSlot>,
    epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PinSlot { Before(String), End }

#[derive(Clone)]
enum Message {
    Hud(hud::Action), SyncTick, #[cfg(feature = "ui-test")] HudTestInput, WindowClose(iced::window::Id), WindowFrame(window_frame::Action), Account(accounts::Action), OpenInWindow(String), SubagentOpen(Option<String>), QuickEntry(quick_entry::Action), Overlay(overlays::Action), Pet(pets::Action), OpenRoutineChat(String), Cron(CronUi), Webhook(webhooks::Action), Profile(profiles::Action), Starmap(starmap::Action), WindowId(Option<iced::window::Id>), WebviewBounds(Option<iced::Rectangle>), WebviewTick, Slash(slash::Action), Onboarding(onboarding::Action), PortalAccent(shell_art::Accent), PortalBackground(shell_art::Ground), PortalArtwork(shell_art::Artwork), PortalLayout { classic: bool }, ColorPicker(color_picker::Action), Connection(connections::Action), Tls(tls_prompt::Action), Bot(bots::Action), Reasoning(reasoning::Action), Notification(notifications::Action), #[cfg(feature = "portal-billing")] Billing(billing::Action), Capability(capabilities::Action), Tray(tray::Action), Starter(starter::Action), UsageStats(usage_stats::Action), UsageFrames(usage_frames::Action), BotScreen(bot_screen::Action),
    Edit(text_editor::Action), Send, Stop, RetryConnection,
    GatewayListing(chat_view::listing::Event),
    MachineChats(chat_view::machines::Event),
    ApprovalResult(chat_view::approval_mode::Reply),
    Goal(chat_view::approval_mode::goal::Action),
    Approve(String, u64, bool), Gateway(u64, remote::Update), GatewayPolicy(remote::Route, bool), GatewayOffline(std::sync::Weak<remote::Connection>), Teams(teams::Action),
    NewChat, SelectChat(String), Search(String), Navigate(Screen), GatewayScope(Option<String>), GatewayQueue(String, String, chat_view::QueueAction),
    ChoosePortal(bool), BaseUrl(String), Model(String), ApiKey(String), SaveProvider,
    Models(models::Action),
    Voice(voice::Action),
    PortalStart, PortalBegun(u64, Result<portal::DeviceLogin, String>), PortalFinished(u64, Result<(), String>), PortalCancel,
    WorkspacePath(String), AddWorkspace, SelectWorkspace(Option<String>), BrowseWorkspace, ProjectDiscovery(project_discovery::Action),
    RenameWorkspace(String), MoveWorkspace(String, bool), WorkspaceName(String), SaveWorkspaceName, CancelWorkspaceRename, WorkspaceMemorySynced(Result<serde_json::Value,String>),
    ArchiveResults(ArchiveScope, Result<serde_json::Value, String>), DismissArchiveResults, OpenPluginPage(plugin_pages::Page), OpenPluginLink(String), Updates(updates::Action), MachineVersions(machine_versions::Action),
    FolderChosen(u64, Result<Option<PathBuf>, String>), Dismiss, DismissRecovery,
    RenameStart, RenameChanged(String), RenameSave, Copy(String), Link(String),
    Scrolled(bool, bool, widget::scrollable::AbsoluteOffset), HistoryPage(u64, chat_scroll::Direction), ChatAnchorMeasured(bool, Option<chat_scroll::Anchor>), RestoreChatScroll(u64), ApplyChatScroll(u64, bool, Option<widget::scrollable::AbsoluteOffset>), FinishChatScrollRestore(u64),
    Files(files::Action), Git(git::GitMessage), Import(imports::Message), Close,
    SystemTheme(iced::theme::Mode), SystemThemePoll, ToggleSidebar, ToggleChatSearch, FlipPanes, ToggleLayout, ToggleAttach, DragWindow,
    SettingsView(settings::View), ToggleSettingsNavigation, HandoffTick,
    /// System motion changes and frames during a floating surface's reveal.
    Motion(motion::Event),
    WindowMinimized(u64, Option<bool>),
    SettingsSearch(String), ProfileSetting(profile_settings::Action), Checkpoint(checkpoint_ui::Action),
    Terminal(terminal::Action), OpenAgentTerminal(String), Artifacts(artifacts::Message), Scheduled(scheduled::Action), Messaging(messaging::Message), LocalGateway(local_gateway::Action), Backup(backup::Action),
    Attachment(attachments::Action),
    ToggleBackdrop, BackdropLoaded(Result<iced::widget::image::Handle,String>),
    DraftIdle(u64), IntroSize(iced::Size),
    Submit(chat_view::Delivery), QueueResume, QueuePause,
    SessionMenu(String), TogglePin(String), ArchiveSession(String, bool), UndoArchive(String),
    ArchiveUndoDone(String, Result<serde_json::Value, String>),
    MessageMenu(u64, usize, usize), Resend(u64, usize), ToggleToolRun(u64, usize, usize, bool), TogglePinnedSection, ToggleAgentChats(String), ToggleFolder(String),
    ComposerMenu, ComposerCut, ComposerCopy, ComposerPaste, ComposerSelectAll, PasteIntoComposer(u64, u64, Option<String>),
    CatalogPinned(u64, String, bool, Result<serde_json::Value, String>),
    /// Reordering pinned chats by dragging (reorderable-list.tsx).
    PinDrag(PinDrag),
    FreeTier(free_tier::Action),
    PinMoved(u64, Result<serde_json::Value, String>),
    CatalogSessionChanged(u64, String, bool, Result<serde_json::Value, String>),
    RenameFor(String),
    CommandSearch(String), CommandSource(command_center::Source), CommandRefresh, CommandOpenSession(String),
    ToggleSessionFilter, ToggleAgentsMenu, PickAgent(String), ToggleThinking(usize, usize), PasteImageCheck(iced::window::Id), PastedImage(u64, u64, bool, Result<Option<std::path::PathBuf>, String>), ArchiveFilter(ArchiveFilter), SessionOrder(session_order::SessionOrder),
    Statusbar(statusbar::Action),
    Appearance(appearance::Action),
    Tab(tabs::Action),
    OpenCommands, Commands(commands::Message), FocusCommands,
    Shortcuts(shortcuts::Message), WindowInput(iced::window::Id, window_keys::Input),
    Vault(vault::Message),
    #[cfg(feature = "ui-test")]
    Capture,
    #[cfg(feature = "ui-test")]
    Captured(iced::window::Screenshot),
}

// API-key messages must not be exposed by widget diagnostics or debug logs.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApiKey(_) => "ApiKey([redacted])", Self::SyncTick => "SyncTick", #[cfg(feature = "ui-test")] Self::HudTestInput => "HudTestInput", Self::Edit(_) => "Edit", Self::Send => "Send", Self::Stop => "Stop",
            Self::GatewayListing(_) => "GatewayListing",
            Self::MachineChats(_) => "MachineChats",
            Self::ApprovalResult(_) => "ApprovalResult",
            Self::Goal(_) => "Goal",
            Self::Approve(..) => "Approve", Self::Gateway(..) => "Gateway", Self::GatewayPolicy(..) => "GatewayPolicy", Self::GatewayOffline(_) => "GatewayOffline", Self::Teams(_) => "Teams",
            Self::NewChat => "NewChat", Self::SelectChat(_) => "SelectChat", Self::Search(_) => "Search", Self::GatewayScope(_) => "GatewayScope", Self::GatewayQueue(..) => "GatewayQueue",
            Self::Navigate(_) => "Navigate", Self::ChoosePortal(_) => "ChoosePortal", Self::BaseUrl(_) => "BaseUrl",
            Self::Model(_) => "Model", Self::SaveProvider => "SaveProvider", Self::PortalStart => "PortalStart",
            Self::Models(_) => "ProviderAction",
            Self::Voice(_) => "VoiceAction",
            Self::PortalBegun(..) => "PortalBegun", Self::PortalFinished(..) => "PortalFinished", Self::PortalCancel => "PortalCancel",
            Self::WorkspacePath(_) => "WorkspacePath", Self::AddWorkspace => "AddWorkspace", Self::SelectWorkspace(_) => "SelectWorkspace",
            Self::RenameWorkspace(_) => "RenameWorkspace", Self::MoveWorkspace(..) => "MoveWorkspace", Self::WorkspaceName(_) => "WorkspaceName", Self::SaveWorkspaceName => "SaveWorkspaceName",
            Self::CancelWorkspaceRename => "CancelWorkspaceRename", Self::WorkspaceMemorySynced(_) => "WorkspaceMemorySynced",
            Self::Updates(_) => "Updates", Self::MachineVersions(_) => "MachineVersions", Self::OpenPluginPage(_) => "OpenPluginPage", Self::OpenPluginLink(_) => "OpenPluginLink", Self::ArchiveResults(..) => "ArchiveResults", Self::DismissArchiveResults => "DismissArchiveResults",
            Self::BrowseWorkspace => "BrowseWorkspace", Self::FolderChosen(..) => "FolderChosen", Self::ProjectDiscovery(_) => "ProjectDiscovery",
            Self::Dismiss | Self::DismissRecovery => "Dismiss", Self::RenameStart => "RenameStart", Self::RenameChanged(_) => "RenameChanged",
            Self::RenameSave => "RenameSave", Self::Copy(_) => "Copy", Self::Link(_) => "Link",
            Self::Scrolled(..) => "Scrolled", Self::HistoryPage(..) => "HistoryPage", Self::ChatAnchorMeasured(..) => "ChatAnchorMeasured", Self::RestoreChatScroll(_) => "RestoreChatScroll", Self::ApplyChatScroll(..) => "ApplyChatScroll", Self::FinishChatScrollRestore(_) => "FinishChatScrollRestore",
            Self::Files(_) => "Files", Self::Git(_) => "Git", Self::Import(_) => "Import", Self::Close => "Close",
            Self::SystemTheme(_) => "SystemTheme", Self::SystemThemePoll => "SystemThemePoll", Self::ToggleSidebar => "ToggleSidebar", Self::ToggleChatSearch => "ToggleChatSearch", Self::FlipPanes => "FlipPanes",
            Self::ToggleSettingsNavigation => "ToggleSettingsNavigation",
            Self::Hud(_)=>"Hud", Self::WindowClose(_)=>"WindowClose", Self::WindowFrame(_)=>"WindowFrame", Self::Account(_)=>"Account", Self::OpenInWindow(_)=>"OpenInWindow", Self::SubagentOpen(_)=>"SubagentOpen", Self::QuickEntry(_)=>"QuickEntry", Self::Overlay(_)=>"Overlay", Self::Pet(_)=>"Pet", Self::OpenRoutineChat(_)=>"OpenRoutineChat", Self::Cron(_)=>"Cron", Self::Webhook(_)=>"Webhook", Self::Profile(_)=>"Profile", Self::Starmap(_)=>"Starmap", Self::WindowId(_)=>"WindowId", Self::WebviewBounds(_)=>"WebviewBounds", Self::WebviewTick=>"WebviewTick", Self::Slash(_)=>"Slash", Self::Onboarding(_)=>"Onboarding", Self::PortalAccent(_)=>"PortalAccent", Self::PortalBackground(_)=>"PortalBackground", Self::ColorPicker(_)=>"ColorPicker", Self::PortalArtwork(_)=>"PortalArtwork", Self::PortalLayout { .. }=>"PortalLayout", Self::Connection(_) | Self::RetryConnection => "Connection", Self::Tls(_)=>"Tls", Self::Bot(_)=>"Bot", Self::Reasoning(_)=>"Reasoning", Self::Notification(_)=> "Notification", #[cfg(feature = "portal-billing")] Self::Billing(_)=>"Billing", Self::Capability(_)=>"Capability", Self::Tray(_)=>"Tray", Self::Starter(_)=>"Starter", Self::UsageStats(_)=>"UsageStats", Self::UsageFrames(_)=>"UsageFrames", Self::BotScreen(_)=>"BotScreen", Self::ToggleLayout => "ToggleLayout", Self::ToggleAttach => "ToggleAttach", Self::DragWindow => "DragWindow", Self::SettingsView(_) => "SettingsView", Self::HandoffTick => "HandoffTick", Self::Motion(_) => "Motion", Self::WindowMinimized(..) => "WindowMinimized", Self::SettingsSearch(_) => "SettingsSearch", Self::ProfileSetting(_) => "ProfileSetting",
            Self::Terminal(_) => "Terminal", Self::OpenAgentTerminal(_) => "OpenAgentTerminal", Self::Artifacts(_) => "Artifacts",
            Self::ToggleBackdrop => "ToggleBackdrop", Self::BackdropLoaded(_) => "BackdropLoaded", Self::DraftIdle(_) => "DraftIdle", Self::IntroSize(_) => "IntroSize",
            Self::Attachment(_) => "Attachment", Self::Scheduled(_) => "Scheduled", Self::Messaging(_) => "Messaging", Self::LocalGateway(_) => "LocalGateway", Self::Backup(_) => "Backup",
            Self::Submit(delivery) => return write!(f, "Submit({delivery:?})"), Self::QueueResume => "QueueResume", Self::QueuePause => "QueuePause",
            Self::SessionMenu(_) => "SessionMenu", Self::TogglePin(_) => "TogglePin", Self::ArchiveSession(..) | Self::UndoArchive(_) | Self::ArchiveUndoDone(..) => "ArchiveSession",
            Self::MessageMenu(..) => "MessageMenu", Self::Resend(..) => "Resend", Self::ToggleToolRun(..) => "ToggleToolRun", Self::TogglePinnedSection => "TogglePinnedSection", Self::ToggleAgentChats(_) => "ToggleAgentChats", Self::ToggleFolder(_) => "ToggleFolder",
            Self::ComposerMenu => "ComposerMenu", Self::ComposerCut => "ComposerCut", Self::ComposerCopy => "ComposerCopy", Self::ComposerPaste => "ComposerPaste", Self::ComposerSelectAll => "ComposerSelectAll", Self::PasteIntoComposer(..) => "PasteIntoComposer",
            Self::CatalogPinned(..) => "CatalogPinned", Self::PinDrag(_) => "PinDrag", Self::FreeTier(action) => return write!(f, "{action:?}"), Self::PinMoved(..) => "PinMoved", Self::CatalogSessionChanged(..) => "CatalogSessionChanged", Self::RenameFor(_) => "RenameFor", Self::ToggleSessionFilter => "ToggleSessionFilter", Self::ToggleAgentsMenu => "ToggleAgentsMenu", Self::PickAgent(_) => "PickAgent", Self::ToggleThinking(..) => "ToggleThinking", Self::PasteImageCheck(..) => "PasteImageCheck", Self::PastedImage(..) => "PastedImage", Self::ArchiveFilter(_) => "ArchiveFilter", Self::SessionOrder(_) => "SessionOrder",
            Self::CommandSearch(_) => "CommandSearch", Self::CommandSource(_) => "CommandSource", Self::CommandRefresh => "CommandRefresh", Self::CommandOpenSession(_) => "CommandOpenSession",
            Self::Statusbar(_) => "Statusbar",
            Self::Appearance(_) => "Appearance",
            Self::Tab(_) => "SessionTab",
            Self::OpenCommands => "OpenCommands", Self::Commands(_) => "Commands", Self::FocusCommands => "FocusCommands",
            Self::Shortcuts(_) => "Shortcuts", Self::WindowInput(..) => "WindowInput",
            Self::Vault(_) => "Vault([redacted])", Self::Checkpoint(_) => "Checkpoint",
            #[cfg(feature = "ui-test")]
            Self::Capture | Self::Captured(_) => "Capture",
        })
    }
}

struct Approval { call: ToolCall, generation: u64 }
struct Banner { text: String, error: bool, undo: Option<archive_undo::Archived> }

/// Connection mode, gateway route and profile folder.
type ProjectOwner = (connections::Mode, String, Option<PathBuf>);

#[derive(Clone, PartialEq, Eq)]
struct ArchiveScope {
    profile_root: PathBuf,
    session_id: Option<String>,
    project_id: Option<String>,
    gateway: Option<(String, u64)>,
}

struct Mercury {
    intro_width:f32, backdrop: bool, backdrop_image: Option<iced::widget::image::Handle>, portal_connected: bool, draft_revision:u64, draft_save_pending:bool,
    /// Identifies the composer draft. It advances whenever the draft is replaced or ended, so a
    /// delayed clipboard read or attachment capture can tell it no longer belongs here.
    draft_epoch:u64,
    library: Option<Library>, sessions: Vec<SessionSummary>, current: Option<SessionSummary>,
    project: Option<Project>, projects: Vec<Project>,
    session: Option<Arc<tokio::sync::Mutex<Session>>>, history: History,
    mounted_turns: Range<usize>,
    rendered: Vec<MarkdownRow>, composer: text_editor::Content,
    config: Config, screen: Screen, search: String, workspace_path: String,
    workspace_rename: Option<(String, String)>,
    archive_results: Option<(ArchiveScope, Vec<(String, String)>)>,
    banner: Option<Banner>, archive_restore: Option<archive_undo::Archived>, approvals: Vec<Approval>, chat: chat_view::View, tls_prompt: Option<tls_prompt::Prompt>,
    run_id: u64, running: bool, stopping: bool, follow_stream: bool, chat_scroll: Option<widget::scrollable::AbsoluteOffset>, chat_anchor: Option<chat_scroll::Anchor>, pending_scroll_restore: bool, scroll_restore_epoch: u64, rename: Option<String>, project_folder: project_folder::Picker<ProjectOwner>,
    portal_login: Option<portal::DeviceLogin>, portal_cancel: Option<CancellationToken>, portal_starting: bool, portal_id: u64,
    files: files::Files, git: git::GitPanel, imports: imports::ImportPanel, terminal: terminal::TerminalPane, artifacts: artifacts::Artifacts,
    dark: bool, sidebar_open: bool, flipped: bool, right_pane: Option<RightPane>, layout_menu: bool, attach_menu: bool,
    capabilities:capabilities::State, billing:billing::State, notifications:notifications::State, profile_settings:profile_settings::State, settings_view: settings::View,
    settings_query: String, settings_navigation_open: bool, fresh_draft: bool,
    models: models::State,
    voice: voice::State,
    draft_files: attachments::DraftFiles,
    draft_outbox: attachments::DraftOutbox,
    agents_menu: bool, thinking_open: std::collections::BTreeSet<(usize, usize)>, session_menu: Option<String>, composer_menu: bool, message_menu: Option<(u64, usize, usize)>, tool_runs_open: std::collections::HashMap<(u64, usize, usize), bool>, pinned_collapsed: bool, agent_chats_folded: Option<String>, folded_folders: std::collections::BTreeSet<String>, pin_drag: Option<PinReorder>, free_tier: free_tier::State, reveal: motion::Reveal, session_filter_menu: bool, archive_filter: ArchiveFilter, session_order: session_order::SessionOrder, has_archived_sessions: bool, modifiers: keyboard::Modifiers, key_clock: window_keys::FocusClock,
    command_search: String, command_source: command_center::Source, command_sessions: Vec<SessionSummary>, command_error: Option<String>,
    reasoning:reasoning::State, return_to_composer:bool,
    /// Group chat: the members still to reply to the current message, in order.
    hud: hud::State,
    sync: sync::State,
    /// A window opened with `--open-session`: it keeps no tab list and runs no background services.
    secondary: bool,
    /// The notice a previous unexpected exit left, shown once the window is usable.
    recovery: Option<recovery::Record>,
    /// A previous unexpected exit's notice, above every screen until dismissed.
    recovery_notice: Option<String>,
    main_window_ready: bool,
    #[cfg(feature = "ui-test")]
    journey: Option<journey::Probe>,
    stream_mode: tokio::sync::watch::Sender<stream_pacing::Mode>,
    visibility_revision: u64,
    minimized: bool,
    accounts: accounts::State,
    webhooks: webhooks::State,
    profiles: profiles::State,
    starmap: starmap::State,
    /// Live child agents of the current chat's turn (Agents page spawn tree).
    subagents: Vec<mercury_engine::subagents::Progress>,
    subagent_open: Option<String>,
    quick_entry: quick_entry::State,
    overlays: overlays::State, window_frame: window_frame::State,
    pets: pets::State,
    cron_ui: CronSidebar,
    statusbar: statusbar::State, bots: bots::State, artwork: Option<shell_art::Artwork>, chat_search: bool, connections: connections::State, onboarding: onboarding::State, slash: slash::State, webview: webview::Host, plugin_page: Option<(String, PathBuf)>, updates: updates::State, machine_versions: machine_versions::State, tray: tray::State, starter: starter::State, usage_stats: usage_stats::State, usage_frames: usage_frames::Collector, bot_screen: bot_screen::State,
    appearance: appearance::State, system_dark: bool, color_picker: color_picker::State,
    /// The last mode the portal reported, kept as the fallback for when KDE's
    /// scheme file becomes unavailable.
    portal_dark: bool,
    tabs: tabs::State,
    commands: commands::Commands,
    shortcuts: shortcuts::State,
    vault: vault::State,
    scheduled: scheduled::Scheduled,
    gateway_pool: std::collections::HashMap<remote::Route, Arc<remote::Connection>>,
    machines: chat_view::machines::List,
    teams: teams::State,
    local_gateway: local_gateway::State,
    checkpoints: checkpoint_ui::State,
    messaging: messaging::Messaging,
    backup: backup::State,
    project_discovery: project_discovery::State,
}

impl Mercury {
    fn new() -> (Self, Task<Message>) {
        free_tier::reserve_on_first_launch();
        let mut app = Self {
            #[cfg(feature = "ui-test")]
            journey: journey::Probe::from_env(),
            intro_width: 960.0, backdrop: Session::default_dir().ok().is_some_and(|dir|backdrop::enabled(&dir)), backdrop_image:None, portal_connected:portal::is_available(), draft_revision:0, draft_save_pending:false, draft_epoch:0,
            library: None, sessions: vec![], current: None, project: None, projects: vec![],
            session: None, history: History::default(), mounted_turns: 0..0, rendered: vec![], composer: text_editor::Content::new(),
            config: Preferences::load(), screen: Screen::Chat, search: String::new(), workspace_path: String::new(),
            workspace_rename: None,
            archive_results: None,
            banner: None, archive_restore: None, approvals: vec![], chat: chat_view::View::default(), tls_prompt: None, run_id: 0, running: false, stopping: false,
            follow_stream: true, chat_scroll: None, chat_anchor: None, pending_scroll_restore: false, scroll_restore_epoch: 0, rename: None, project_folder: Default::default(), portal_login: None, portal_cancel: None, portal_starting: false, portal_id: 0,
            files: files::Files::new(), git: git::GitPanel::new(PathBuf::new()), imports: imports::ImportPanel::default(), terminal: terminal::TerminalPane::new(), artifacts: artifacts::Artifacts::default(),
            dark: false, sidebar_open: true, flipped: false, right_pane: None, layout_menu: false, attach_menu: false,
            capabilities:capabilities::State::default(), billing:billing::State::default(), notifications:notifications::State::default(), profile_settings:profile_settings::State::default(), settings_view: settings::View::default(),
            settings_query: String::new(), settings_navigation_open: false, fresh_draft: false,
            models: models::State::default(),
            voice: voice::State::default(),
            draft_files: attachments::DraftFiles::default(),
            draft_outbox: attachments::DraftOutbox::default(),
            agents_menu: false, thinking_open: Default::default(), session_menu: None, composer_menu: false, message_menu: None, tool_runs_open: std::collections::HashMap::new(), pinned_collapsed: false, agent_chats_folded: None, folded_folders: Default::default(), pin_drag: None, free_tier: free_tier::State::default(), reveal: motion::Reveal::default(), session_filter_menu: false, archive_filter: ArchiveFilter::Active, session_order: session_order::SessionOrder::default(), has_archived_sessions: false, modifiers: keyboard::Modifiers::default(), key_clock: window_keys::FocusClock::default(),
            command_search: String::new(), command_source: command_center::Source::All, command_sessions: Vec::new(), command_error: None,
            reasoning:reasoning::State::default(), return_to_composer:false, hud: hud::State::default(), sync: sync::State::default(), secondary: false, recovery: None, recovery_notice: None, main_window_ready: false, stream_mode: tokio::sync::watch::channel(stream_pacing::Mode::Visible).0, visibility_revision: 0, minimized: false, accounts: accounts::State::default(), webhooks: webhooks::State::default(), profiles: profiles::State::default(), starmap: starmap::State::default(), subagents: Vec::new(), subagent_open: None, quick_entry: quick_entry::State::default(), overlays: overlays::State::default(), window_frame: window_frame::State::default(), pets: pets::State::default(), cron_ui: CronSidebar { open: true, visible: 3, ..Default::default() }, statusbar: statusbar::State::default(), bots: bots::State::default(), artwork: None, chat_search: false, connections: connections::State::default(), onboarding: onboarding::State::default(), slash: slash::State::default(), webview: webview::Host::default(), plugin_page: None, updates: updates::State::open(), machine_versions: machine_versions::State::default(), tray: tray::State::load(), starter: starter::State::load(), usage_stats: usage_stats::State::load(), usage_frames: usage_frames::Collector::load(), bot_screen: bot_screen::State::default(),
            appearance: appearance::State::default(), system_dark: false, color_picker: color_picker::State::default(), portal_dark: false,
            tabs: tabs::State::default(),
            commands: commands::Commands::default(),
            shortcuts: shortcuts::State::default(),
            vault: vault::State::default(),
            scheduled: scheduled::Scheduled::new(),
            gateway_pool: std::collections::HashMap::new(),
            machines: chat_view::machines::List::default(),
            teams: teams::State::default(),
            local_gateway: local_gateway::State::default(),
            checkpoints: checkpoint_ui::State::default(),
            messaging: messaging::Messaging::default(),
            backup: backup::State::default(),
            project_discovery: project_discovery::State::default(),
        };
        // Restore private credentials and generation options before any chat
        // connection captures its startup provider configuration.
        app.models = models::State::open(&mut app.config, Preferences::endpoint().as_deref());
        match Library::open_default() {
            Ok(library) => {
                app.statusbar = statusbar::State::load(library.root());
                app.bots.refresh(Some(&library));
                let choices = shell_art::load_choices(library.root());
                app.artwork = shell_art::shell_artwork(library.root(), &choices);
                app.connections = connections::State::load(library.root());
                // A launch request in the same arguments outranks a sign-in link (handoff_ipc).
                app.connections.handoff_uri = handoff_ipc::sign_in_argument(std::env::args());
                app.appearance = appearance::State::load(library.root());
                app.dark = app.appearance.preferences.dark(app.system_dark);
                app.shortcuts = shortcuts::State::load(library.root());
                app.profile_settings=profile_settings::State::load(library.root());
                app.project_discovery=project_discovery::State::load(library.root());
                app.notifications=notifications::State::load(library.root());
                let requested = secondary_session();
                app.secondary = requested.is_some();
                app.pets.load_active(library.root());
                app.library = Some(library);
                app.start_recovery();
                let active = app.startup_catalog(requested.as_deref());
                app.restore_gateway_chat(active);
            }
            Err(error) => app.error(crate::tr_format!("Could not open your chat library: {error:#}", "无法打开聊天库：{error:#}", "無法開啟聊天資料庫：{error:#}")),
        }
        app.voice = voice::State::open();
        let mut initial = vec![];
        if app.profile_settings.saved.auto_archive { initial.push(Task::done(Message::ProfileSetting(profile_settings::Action::Maintain))); }
        let voice_events = iced::futures::stream::unfold(app.voice.events(), |receiver| async move { receiver.recv().await.ok().map(|event| (event, receiver)) });
        initial.push(Task::run(voice_events, |(epoch, signal)| Message::Voice(voice::Action::Signal(epoch, signal))));
        // A free-tier guest is not signed in yet, but Portal still lists its models; without the list
        // the composer cannot tell the model takes an effort level, so the reasoning control is hidden.
        if app.ready() || app.is_portal() {initial.push(Task::done(Message::Models(models::Action::Refresh)));}
        if !app.secondary { app.quick_entry.register(); initial.push(updates::at_startup(&mut app)); initial.push(capabilities::at_launch(&app)); }
        let (main_window, open) = accessibility::open(
            window_settings(app.appearance.preferences.ui_scale as f32 / 100.0),
            |id| Message::WindowId(Some(id)), |id| Message::WindowInput(id, window_keys::Input::Read),
        );
        app.webview.window = Some(main_window);
        // Resolve the OS theme before the first window exists, so the first frame
        // already uses the system light/dark choice instead of repainting after
        // the theme query returns.
        initial.insert(0, iced::system::theme().map(Message::SystemTheme).chain(open));
        #[cfg(feature = "ui-test")]
        if std::env::var_os("MERCURY_OPEN_ARTIFACT").is_some() {
            app.onboarding.open = false;
            initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_secs(2)).await; }, |_| Message::Navigate(Screen::Artifacts)));
        }
        let profile = app.library.as_ref().map(|library| library.root().to_path_buf());
        let workspace = app.workspace();
        // Background services belong to the first window only; a second one would run every job twice.
        if !app.secondary { initial.push(app.scheduled.reset(profile, workspace).map(Message::Scheduled)); }
        // The HUD hook also runs on screen (no capture), so the native frost and fade can be photographed.
        #[cfg(feature = "ui-test")]
        if std::env::var_os("MERCURY_TEST_HUD").is_some() {
            app.onboarding.open = false;
            initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(600)).await; }, |_| Message::Hud(hud::Action::Toggle)));
            #[cfg(target_os = "macos")]
            if std::env::var_os("MERCURY_TEST_HUD_INPUT").is_some() {
                initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(3000)).await; }, |_| Message::HudTestInput));
            }
        }
        #[cfg(feature = "ui-test")]
        if std::env::var_os("MERCURY_TEST_CAPTURE").is_some() {
            if std::env::var_os("MERCURY_TEST_PET").is_some() {
                app.onboarding.open = false;
                initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(500)).await; }, |_| Message::Overlay(overlays::Action::TogglePet)));
            }
            if std::env::var_os("MERCURY_TEST_QUICK").is_some() {
                app.onboarding.open = false;
                initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(600)).await; }, |_| Message::QuickEntry(quick_entry::Action::Hotkey)));
                initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(1000)).await; }, |_| Message::QuickEntry(quick_entry::Action::Text("Summarize my unread mail".into()))));
            }
            initial.push(Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(1800)).await; }, |_| Message::Capture));
        }
        if app.backdrop { initial.push(Self::load_backdrop()); }
        initial.push(Task::done(Message::UsageStats(usage_stats::Action::Due)));
        initial.push(Task::done(Message::UsageFrames(usage_frames::Action::Deliver)));
        if !app.connections.handoff_uri.is_empty() {
            app.screen = Screen::Provider; app.settings_view = settings::View::Gateways;
        }
        if std::env::args().any(|argument| argument == "--sign-in") {
            app.config = app.portal_config();
            app.screen = Screen::Provider; app.settings_view = settings::View::Accounts;
            initial.push(Task::done(Message::PortalStart));
        }
        // The sidebar's machine card lists every agent on this device.
        let _ = profiles::update(&mut app, profiles::Action::Refresh);
        initial.append(&mut app.chat.tasks);
        initial.push(free_tier::start(&mut app));
        (app, Task::batch(initial))
    }
    fn subscription(&self) -> Subscription<Message> {
        // A tab drag ends wherever the button is released.
        // A pin drag ends wherever the button comes up; it drops on the row under the pointer.
        let pin_drag = if self.pin_drag.is_some() { iced::event::listen_with(|event,_,_| matches!(event, iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left))).then_some(Message::PinDrag(PinDrag::Drop))) } else { Subscription::none() };
        let tab_drag=if self.tabs.dragging.is_some() {iced::event::listen_with(|event,_,_|matches!(event,iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left))).then_some(Message::Tab(tabs::Action::Release)))} else {Subscription::none()};
        let maintain=if self.profile_settings.saved.auto_archive {iced::time::every(std::time::Duration::from_secs(3600)).map(|_|Message::ProfileSetting(profile_settings::Action::Maintain))}else{Subscription::none()};
        let memory=if self.statusbar.preferences.visible && self.statusbar.shows("system-resources") {iced::time::every(std::time::Duration::from_secs(3)).map(|_|Message::Statusbar(statusbar::Action::Memory(None)))}else{Subscription::none()};
        let clock=if self.statusbar.preferences.visible && ((self.running && self.statusbar.shows("running-timer")) || self.statusbar.shows("session-timer")) {iced::time::every(std::time::Duration::from_secs(1)).map(|_|Message::Statusbar(statusbar::Action::Tick))}else{Subscription::none()};
        // KDE's portal can stay stale for the whole session, so keep reading the
        // active scheme while the app follows the system appearance.
        let system_theme=if self.appearance.preferences.mode==appearance::Mode::System && appearance::kde_session() {iced::time::every(std::time::Duration::from_secs(5)).map(|_|Message::SystemThemePoll)}else{Subscription::none()};
        let preview=if self.screen==Screen::Artifacts && self.artifacts.html_preview().is_some() {iced::time::every(std::time::Duration::from_millis(500)).map(|_|Message::WebviewTick)}else{Subscription::none()};
        // Keep an idle goal's age current, so its dismissal appears while the window sits open.
        let goal=if self.chat.goal.wants_read(self.chat.session_id(), self.run_id) {iced::time::every(std::time::Duration::from_secs(60)).map(|_|Message::Goal(chat_view::approval_mode::goal::Action::Tick))}else{Subscription::none()};
        // The main window's id, for the native preview webview (window::latest can run before it opens).
        let window=iced::window::open_events().map(|id|Message::WindowId(Some(id)));
        let window = if window_frame::INTEGRATED { Subscription::batch([window, window_frame::subscription()]) } else { window };
        Subscription::batch([if HANDOFF_PRIMARY.load(std::sync::atomic::Ordering::Relaxed) { iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::HandoffTick) } else { Subscription::none() },pin_drag,tab_drag,maintain,memory,clock,preview,goal,window,iced::event::listen_with(notifications::focus),iced::event::listen_with(attachments::drop_event), iced::event::listen_with(paste_image_event), iced::event::listen_with(window_input_event), iced::window::close_requests().map(Message::WindowClose), self.quick_entry.subscription(), if self.voice.preferences.wake_word && !self.voice.wake_listening { iced::time::every(std::time::Duration::from_secs(5)).map(|_| Message::Voice(voice::Action::WakeArm)) } else { Subscription::none() }, overlays::subscription(self), iced::event::listen_with(quick_entry_window_event), system_theme, iced::system::theme_changes().map(Message::SystemTheme), self.scheduled.subscription().map(Message::Scheduled), sync::subscription(), self.reveal.subscription().map(Message::Motion), self.hud.subscription().map(Message::Hud), self.free_tier.subscription(self.running), if self.usage_stats.sharing() { iced::time::every(std::time::Duration::from_secs(3600)).map(|_| Message::UsageStats(usage_stats::Action::Due)) } else { Subscription::none() }, usage_frames::subscription(self), if self.updates.at_startup && !self.secondary { iced::time::every(updates::RECHECK).map(|_| Message::Updates(updates::Action::Recheck)) } else { Subscription::none() }, bot_screen::subscription(self)])
    }
    /// Read the clipboard's image and attach it. `fallback_to_text` pastes the clipboard's text
    /// when it holds no image (the menu); the Ctrl+V listener passes false.
    fn paste_clipboard(&mut self, fallback_to_text: bool) -> Task<Message> {
        self.composer_menu = false;
        let epoch = self.run_id;
        let draft = self.draft_epoch;
        Task::perform(
            async {
                tokio::task::spawn_blocking(attachments::clipboard_image).await
                    .map_err(|e| e.to_string()).and_then(|result| result)
            },
            move |result| Message::PastedImage(epoch, draft, fallback_to_text, result))
    }
    fn error(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some((_, origin)) = text.split_once("TLS_CERT_REQUIRED:")
            && let Some(root) = self.library.as_ref().map(|library| library.root().to_owned())
            && let Some(prompt) = tls_prompt::load(&root, origin.trim())
        {
            self.tls_prompt = Some(prompt);
            return;
        }
        self.banner = Some(Banner { text, error: true, undo: None });
    }
    fn note(&mut self, text: impl Into<String>) { self.banner = Some(Banner { text: text.into(), error: false, undo: None }); }
    /// Dismiss the notice the press belongs to, leaving the other one in place.
    fn dismiss(&mut self, message: Message) {
        if matches!(message, Message::DismissRecovery) { self.recovery_notice = None; } else { self.banner = None; }
    }
    /// The profile folder whose records this window owns, if it is the first desktop process.
    fn recovery_root(&self) -> Option<PathBuf> {
        let primary = HANDOFF_PRIMARY.load(std::sync::atomic::Ordering::Relaxed);
        if !owns_recovery(primary, self.secondary) { return None; }
        self.library.as_ref().map(|library| library.root().to_owned())
    }
    /// Keep a previous unexpected exit as a pending notice, and record this launch as running.
    fn start_recovery(&mut self) {
        if let Some(root) = self.recovery_root() { self.recovery = recovery::begin(&root); }
    }
    /// A deliberate exit (quitting, or handing off to the installer): the next launch is normal.
    fn finish_recovery(&self) {
        if let Some(root) = self.recovery_root() { recovery::finished(&root); }
    }
    /// Show the one notice after the main window can draw it, then consume it.
    fn notice_recovery(&mut self, was_ready: bool) {
        if !self.main_window_ready { return; }
        if was_ready { return; }
        if self.recovery.take().is_none() { return; }
        if let Some(root) = self.library.as_ref().map(|library| library.root().to_owned()) {
            recovery::noticed(&root);
            self.recovery_notice = Some(recovery::notice(&root));
        }
    }
    /// The machine and profile a project folder is chosen for.
    fn project_owner(&self) -> ProjectOwner {
        (self.connections.config.mode, self.chat.route_event_key(), self.library.as_ref().map(|library| library.root().to_owned()))
    }
    /// Projects are folders on this computer. Says so when another machine is selected.
    fn local_projects(&mut self) -> bool {
        let local = self.connections.config.mode == connections::Mode::Local;
        if !local { self.error(tr("Folders on this computer can only be added as projects while This computer is selected.")); }
        local
    }
    /// Switching machine or profile is a message, so the one after it finds a picker request the
    /// selection has left and drops it. Returning to that selection later cannot revive it.
    fn retire_stale_project_folder(&mut self) {
        if self.project_folder.is_open() {
            let owner = self.project_owner();
            self.project_folder.retire_unless(&owner);
        }
    }
    /// The palette's Open Folder: refused before leaving the current screen when it cannot run.
    fn open_folder_as_project(&mut self) -> Task<Message> {
        if self.running || !self.local_projects() { return Task::none(); }
        self.screen = Screen::Workspaces;
        self.browse_project_folder(true)
    }
    fn browse_project_folder(&mut self, add: bool) -> Task<Message> {
        if self.running || !self.local_projects() { return Task::none(); }
        let Some(id) = self.project_folder.open(self.project_owner(), add) else { return Task::none() };
        Task::perform(async { tokio::task::spawn_blocking(|| choose_folder(picker::choose)).await.map_err(|e| e.to_string()).and_then(|r| r) }, move |chosen| Message::FolderChosen(id, chosen))
    }
    fn project_folder_chosen(&mut self, id: u64, chosen: Result<Option<PathBuf>, String>) -> Task<Message> {
        let Some(add) = self.project_folder.settle(id, &self.project_owner()) else { return Task::none() };
        match chosen {
            Ok(Some(path)) => { self.workspace_path = path.to_string_lossy().into_owned(); if add { return self.add_project_folder(); } }
            Ok(None) => {}
            Err(error) => self.error(error),
        }
        Task::none()
    }
    fn add_project_folder(&mut self) -> Task<Message> {
        if self.running || !self.local_projects() { return Task::none(); }
        let Some(library) = &self.library else { return Task::none() };
        match library.add_project(&expand_path(self.workspace_path.trim())) {
            Ok(project) => {
                let root = library.root().to_owned();
                self.projects = library.projects().unwrap_or_default();
                self.workspace_path.clear();
                Task::batch([self.update(Message::SelectWorkspace(Some(project.id))), self.sync_workspace_memory(root)])
            }
            Err(error) => { self.error(crate::tr_format!("Could not add workspace: {error:#}", "无法添加工作区：{error:#}", "無法新增工作區：{error:#}")); Task::none() }
        }
    }
    fn show_memory_recall(&mut self, status: mercury_engine::RecallStatus) {
        if status.count == 0 {
            self.note(format!("{} recalled context", status.provider_label));
        } else {
            let noun = if status.count == 1 { "memory" } else { "memories" };
            self.note(format!("{} recalled {} {noun}", status.provider_label, status.count));
        }
    }
    fn is_portal(&self) -> bool { self.config.kind.is_auto() && portal::is_portal(&self.config.base_url) }
    fn portal_config(&self) -> Config {
        Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: portal::INFERENCE.into(), model: if self.is_portal() { self.config.model.clone() } else { mercury_engine::environment::var("MERCURY_MODEL").ok().flatten().unwrap_or_else(|| portal::AUTO_MODEL.into()) }, api_key: String::new() }
    }
    fn ready(&self) -> bool { self.config.validate().is_ok() && (!self.is_portal() || self.portal_connected) }
    fn workspace(&self) -> Option<PathBuf> {
        if self.chat.is_remote() { return None; }
        self.current.as_ref().and_then(|session| self.library.as_ref().and_then(|library| library.workspace_for_session(&session.id).ok().flatten())
            .or_else(|| Some(session.directory.join("workspace"))))
    }
    fn chat_project(&self) -> Option<&Project> {
        if self.chat.is_remote() { return None; }
        self.current.as_ref().and_then(|current| current.project_id.as_ref()).and_then(|id| self.projects.iter().find(|project| &project.id == id))
    }
    fn archive_scope(&self) -> Option<ArchiveScope> {
        let (session_id, project_id) = match &self.current {
            Some(session) => (Some(session.id.clone()), None),
            None => (None, self.project.as_ref().map(|project| project.id.clone())),
        };
        let gateway = if self.chat.is_remote() {
            if !self.chat.ready || session_id.is_none() { return None; }
            Some((self.chat.route_key()?, self.run_id))
        } else {
            None
        };
        Some(ArchiveScope {
            profile_root: self.library.as_ref()?.root().to_owned(),
            session_id,
            project_id,
            gateway,
        })
    }
    fn load_backdrop() -> Task<Message> {
        Task::perform(async { tokio::task::spawn_blocking(backdrop::texture).await.map_err(|e|e.to_string()).and_then(|r|r) },Message::BackdropLoaded)
    }
    fn draft_timer(&self)->Task<Message> {
        let revision=self.draft_revision;
        Task::perform(async move { tokio::time::sleep(std::time::Duration::from_millis(180)).await; revision }, Message::DraftIdle)
    }
    fn save_draft(&mut self) -> Result<(), String> {
        if self.chat.remote_not_ready() { return Ok(()); }
        let Some(directory) = self.current.as_ref().map(|current| current.directory.clone()) else { return Ok(()); };
        let draft = self.composer.text();
        self.draft_outbox.persist(&directory, &draft)
    }
    /// Save the open draft now. A failed write stays in the outbox and is reported, so
    /// switching chats or leaving the editor still works while the disk is full.
    fn remember_draft(&mut self) {
        if let Err(error) = self.save_draft() {
            self.error(crate::tr_format!("Could not save your draft: {error}", "无法保存草稿：{error}", "無法儲存草稿：{error}"));
        }
    }
    /// The draft a chat shows on reopen: an unsaved write wins over the last committed file.
    fn saved_or_pending_draft(&self, directory: &Path) -> String {
        self.draft_outbox.pending(directory).map(str::to_owned)
            .unwrap_or_else(|| std::fs::read_to_string(directory.join("draft.txt")).unwrap_or_default())
    }
    /// Stop cancels a send still waiting for acknowledgement, otherwise it stops the reply.
    fn can_stop(&self) -> bool { self.running || self.chat.submitting }
    /// The remote scope of chat `id`, including rows outside the currently open scope.
    fn window_scope(&self, id: &str) -> WindowScope {
        if !self.chat.is_remote() { return WindowScope::default(); }
        let summary = self.sessions.iter().find(|summary| summary.id == id);
        let (project, roster) = summary.map_or_else(
            || (self.chat.scope.clone(), self.chat.roster_audience.clone()),
            |summary| (summary.project_id.clone(), summary.roster_audience.clone()),
        );
        WindowScope { project: project.filter(|_| roster.is_none()), roster }
    }
    /// Wake listening holds the microphone without speaking over dictation.
    fn reads_replies_now(&self) -> bool {
        let voice = &self.voice;
        let dictating = !voice.wake_listening && (voice.recording || voice.authorizing);
        (voice.preferences.auto_read || voice.conversation) && voice.speech_unavailable().is_none() && !dictating && !voice.finishing
    }
    /// Read a finished reply aloud during auto-read or a voice conversation.
    fn read_finished_reply(&mut self) -> Task<Message> {
        self.voice.end_unspoken_conversation();
        let wait_for_dictation = self.voice.defer_automatic_reply();
        if (self.reads_replies_now() || wait_for_dictation)
            && let Some((turn_index, turn))=self.history.turns.iter().enumerate().next_back()
            && turn.status==mercury_engine::Status::Complete
            && let Some((entry_index,Entry::Assistant{text,..}))=turn.entries.iter().enumerate().rev().find(|(_,entry)|matches!(entry,Entry::Assistant{text,..} if !text.trim().is_empty())) {
            return self.read_reply(format!("{turn_index}:{entry_index}"), text.clone());
        }
        Task::none()
    }
    fn save_tabs(&mut self) {
        if self.secondary { return; }
        if self.connections.config.mode != connections::Mode::Local { return; }
        if let Some(library) = &self.library && let Err(error) = self.tabs.save(library.root()) { self.error(crate::tr_format!("Could not save session tabs: {error}", "无法保存会话标签页：{error}", "無法儲存工作階段分頁：{error}")); }
    }
    fn clear_draft_files(&mut self) {
        if !self.draft_files.files.is_empty() && let Some(current) = &self.current
            && let Err(error) = self.draft_files.replace(&current.directory, vec![]) { self.error(error); }
    }
    /// Ends the composer draft. A clipboard read or capture started for it checks this before it
    /// lands, so a delayed result cannot join the next draft of the same chat.
    fn advance_draft_epoch(&mut self) {
        self.draft_epoch = self.draft_epoch.wrapping_add(1);
        // Discarded callbacks cannot release their slots in the next draft.
        self.draft_files.pending = 0;
        self.draft_files.picking = None;
        #[cfg(feature = "video-frames")]
        { self.draft_files.video = None; }
    }
    fn visible_session(&self, summary: &SessionSummary) -> bool {
        !hides_as_draft(self.fresh_draft, self.chat.is_remote(),
            self.current.as_ref().is_some_and(|current| current.id == summary.id))
    }
    fn open_chat(&mut self, summary: SessionSummary) {
        self.open_gateway_chat(summary);
    }
    fn create_chat(&mut self) {
        if self.running { return; }
        if self.connections.config.mode != connections::Mode::Local { self.create_gateway_chat(); return; }
        if self.draft_files.pending > 0 { self.note(tr("Wait for the attachment to finish before opening another tab.")); return; }
        self.voice.stop_all();
        if self.current.as_ref().is_some_and(|summary| tabs::draft_surface(summary, &self.history))
            && self.composer.text().trim().is_empty() && self.draft_files.files.is_empty()
            && self.draft_files.pending == 0
            && self.current.as_ref().is_some_and(|current| current.project_id.as_deref() == self.project.as_ref().map(|project| project.id.as_str())) {
            self.fresh_draft = true; self.screen = Screen::Chat;
            if let Some(current) = &self.current { self.tabs.activate(current, true); } self.save_tabs(); return;
        }
        let Some(library) = self.library.clone() else { return; };
        let project = self.project.as_ref().map(|project| project.id.clone());
        let reusable = self.tabs.reusable(&library, project.as_deref()).or_else(|| {
            library.sessions(project.as_deref()).ok().and_then(|sessions| sessions.into_iter().find(tabs::pristine))
        });
        if let Some(summary) = reusable {
            let id = summary.id.clone(); self.open_chat(summary);
            if self.current.as_ref().is_some_and(|current| current.id == id) { return; }
        }
        self.create_gateway_chat();
    }
    fn sync_workspace_memory(&self, root: PathBuf) -> Task<Message> {
        if !mercury_gateway::stock_plugins::has_memory_plugin() {
            return Task::none();
        }
        Task::perform(
            local_gateway::catalog_request(root, self.config.clone(), "plugins.memory.sync", serde_json::json!({})),
            Message::WorkspaceMemorySynced,
        )
    }
    fn local_import_route(&self) -> bool {
        self.connections.config.mode == connections::Mode::Local && !self.chat.is_remote()
    }

    fn send(&mut self) -> Task<Message> {
        // Enter can repeat before the native attachment picker takes focus.
        if self.picking_file() {
            return Task::none();
        }
        // This chat's machine is unreachable: Send is held while the composer strip says so, and
        // the draft stays exactly as typed.
        if self.connection_lost() {
            return Task::none();
        }
        let prompt = self.composer.text().trim().to_owned();
        if let Some(path) = imports::command_path(&prompt) {
            return self.import_from_composer(path);
        }
        self.send_prompt(prompt, true)
    }
    /// The composer's two sends: Queue waits for the reply to finish, Interrupt replaces the
    /// reply it names. Both wait for a loading attachment, so no file is left behind. Idle, both
    /// are the ordinary send: a slash command is answered here and a prompt the sign-up flow
    /// holds stays held, so neither may reach the provider as gateway text.
    /// Whether a running reply can be replaced right now: the connection speaks the interrupting
    /// admission, and the running turn named the admission an interruption would stop.
    fn can_interrupt(&self) -> bool {
        self.running
            && self.chat.active_admission.is_some()
            && self.chat.connection.as_ref().is_some_and(|connection| !connection.is_stock())
    }
    fn deliver_from_composer(&mut self, delivery: chat_view::Delivery) -> Task<Message> {
        if self.connection_lost() { return Task::none(); }
        let prompt = self.composer.text().trim().to_owned();
        if !self.running || imports::command_path(&prompt).is_some() { return self.send(); }
        if delivery == chat_view::Delivery::Interrupt {
            if !self.can_interrupt() {
                self.note(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message."));
                return Task::none();
            }
            return self.submit_gateway_interrupt(prompt);
        }
        if self.draft_files.pending > 0 { self.note(tr("Wait for the attachment to finish before queueing.")); return Task::none(); }
        self.submit_gateway(prompt)
    }
    fn send_prompt(&mut self, prompt: String, from_composer: bool) -> Task<Message> {
        if self.connection_lost() { return Task::none(); }
        if self.slash.history_busy == Some(self.run_id) {
            self.note(tr("Wait for the chat history update to finish."));
            return Task::none();
        }
        // A pending attachment belongs to this draft: Enter cannot submit or run a
        // slash command until staging finishes, and the notice says why.
        if from_composer && self.draft_files.pending > 0 {
            self.note(tr("Adding attachment…"));
            return Task::none();
        }
        if let Some(task) = slash::run_with_origin(self, &prompt, from_composer) { return task; }
        let no_files = !from_composer || self.draft_files.files.is_empty();
        if no_files && starter::hold(self, &prompt, from_composer) { return Task::none(); }
        if prompt.is_empty() && no_files { return Task::none(); }
        self.submit_gateway_prompt(prompt, from_composer)
    }
    fn palette_context(&self) -> commands::Context {
        commands::Context { can_attach: self.can_attach_file(), running: self.running, composer_has_text: !self.composer.text().trim().is_empty(), queued: self.chat.pending_queue.iter().any(|entry| entry.status == "parked"), terminal_visible: self.right_pane == Some(RightPane::Terminal) }
    }
    fn palette_command(&mut self, command: commands::Command) -> Task<Message> {
        use commands::Command;
        match command {
            Command::NewSession => self.update(Message::NewChat),
            Command::Settings => self.update(Message::Navigate(Screen::Provider)),
            Command::Capabilities => self.update(Message::Navigate(Screen::Tools)),
            Command::Artifacts => self.update(Message::Navigate(Screen::Artifacts)),
            Command::Navigate(screen) => self.update(Message::Navigate(screen)),
            Command::OpenFolder => self.open_folder_as_project(),
            Command::AttachFile => widget::operation::focus(COMPOSER_ID).chain(self.attachment_action(attachments::Action::Choose)),
            Command::Models => self.update(Message::SettingsView(settings::View::Models)),
            Command::Accounts => self.update(Message::SettingsView(settings::View::Accounts)),
            Command::About => self.update(Message::Navigate(Screen::About)),
            Command::ToggleSidebar => self.update(Message::ToggleSidebar),
            Command::ToggleStatusbar=>self.update(Message::Statusbar(statusbar::Action::ToggleVisible)),
            Command::ToggleHud=>self.update(Message::Hud(hud::Action::Toggle)),
            Command::TogglePet=>self.update(Message::Overlay(overlays::Action::TogglePet)),
            Command::FlipPanes => self.update(Message::FlipPanes),
            Command::Files => self.update(Message::Navigate(Screen::Files)),
            Command::Review => self.update(Message::Navigate(Screen::Git)),
            Command::Terminal => self.update(Message::Navigate(Screen::Terminal)),
            Command::NewTerminal => { self.screen = Screen::Chat; self.right_pane = Some(RightPane::Terminal); self.sync_terminal_context(); self.terminal.update(terminal::Action::New).map(Message::Terminal) }
            Command::Stop => self.update(Message::Stop),
            Command::Decide(allow) => self.answer_palette_review(allow),
            Command::QueueCurrent => self.update(Message::Submit(chat_view::Delivery::Queue)),
            Command::ResumeQueue => self.update(Message::QueueResume),
            Command::Shortcuts => self.update(Message::SettingsView(settings::View::Shortcuts)),
            Command::Welcome => { self.onboarding.open = true; Task::none() }
        }
    }
    fn tab_action(&mut self, action: tabs::Action) -> Task<Message> {
        use tabs::Action;
        let pressed = matches!(&action, Action::Press(_));
        match action {
            Action::Press(id) | Action::Select(id) => {
                if pressed && self.modifiers.command() { return self.tab_action(Action::Close(id)); }
                if self.current.as_ref().is_some_and(|current| current.id == id) {
                    self.screen = Screen::Chat; self.tabs.active = Some(id.clone()); self.tabs.menu = None;
                    self.fresh_draft = self.current.as_ref().is_some_and(|summary| tabs::draft_surface(summary, &self.history));
                    self.refresh_archived_availability();
                } else {
                    if self.running { self.note(tr("Stop the current response before switching session tabs.")); return Task::none(); }
                    if self.draft_files.pending > 0 { self.note(tr("Wait for the attachment to finish before switching tabs.")); return Task::none(); }
                    let summary = self.find_chat(&id);
                    if let Some(summary) = summary { self.open_chat(summary); } else { self.error(tr("This session is no longer in the local library.")); return Task::none(); }
                }
                if pressed { self.tabs.dragging = Some(id.clone()); }
                self.save_tabs();
                let index = self.tabs.entries.iter().position(|tab| tab.id == id).unwrap_or(0);
                let offset: f32 = self.tabs.entries.iter().take(index).map(tabs::tab_width).sum();
                return Task::batch([widget::operation::focus(COMPOSER_ID), widget::operation::snap_to_end(SCROLL_ID),
                    widget::operation::scroll_to("mercury-session-tabs", widget::operation::AbsoluteOffset { x: Some(offset), y: None })]);
            }
            Action::Close(id) => {
                let current = self.current.as_ref().is_some_and(|current| current.id == id);
                if current && (self.running || self.draft_files.pending > 0) { self.note(tr("This session is still working. Stop the response before closing its tab.")); return Task::none(); }
                if current && let Err(error) = self.save_draft() { self.error(error); return Task::none(); }
                let previous = self.tabs.clone();
                let next = self.tabs.close(&id);
                if current {
                    if let Some(next) = next {
                        if let Some(summary) = self.find_chat(&next) {
                            self.open_chat(summary);
                            if self.current.as_ref().is_none_or(|current| current.id != next) { self.tabs = previous; return Task::none(); }
                        } else { self.tabs = previous; self.error(tr("Could not open the next session tab.")); return Task::none(); }
                    } else {
                        self.current = None; self.session = None; self.history = History::default(); self.rebuild_markdown();
                        self.composer = text_editor::Content::new();
                        self.create_chat();
                    }
                }
                self.save_tabs();
            }
            Action::CloseOthers(id) => {
                if !self.tabs.entries.iter().any(|tab| tab.id == id) { return Task::none(); }
                if self.current.as_ref().is_none_or(|current| current.id != id) {
                    let task = self.tab_action(Action::Select(id.clone()));
                    if self.current.as_ref().is_none_or(|current| current.id != id) { return task; }
                }
                let others: Vec<_> = self.tabs.entries.iter().filter(|tab| tab.id != id).map(|tab| tab.id.clone()).collect();
                for other in others { self.tabs.close(&other); } self.tabs.active = Some(id); self.save_tabs();
            }
            Action::CloseToRight(id) => {
                if let Some(index) = self.tabs.entries.iter().position(|tab| tab.id == id) {
                    let right: Vec<_> = self.tabs.entries.iter().skip(index + 1).map(|tab| tab.id.clone()).collect();
                    if self.current.as_ref().is_some_and(|current| right.contains(&current.id)) {
                        let task = self.tab_action(Action::Select(id.clone()));
                        if self.current.as_ref().is_none_or(|current| current.id != id) { return task; }
                    }
                    for other in right { self.tabs.close(&other); } self.save_tabs();
                }
            }
            Action::CloseAll => {
                if self.running || self.draft_files.pending > 0 { self.note(tr("Stop the current response before closing all session tabs.")); return Task::none(); }
                if let Err(error) = self.save_draft() { self.error(error); return Task::none(); }
                let ids: Vec<_> = self.tabs.entries.iter().map(|tab| tab.id.clone()).collect();
                for id in ids { self.tabs.close(&id); }
                self.current = None; self.session = None; self.history = History::default(); self.rebuild_markdown();
                self.composer = text_editor::Content::new();
                self.create_chat(); self.save_tabs();
            }
            Action::Reopen => {
                if self.running { self.note(tr("Stop the current response before reopening a session tab.")); return Task::none(); }
                while let Some(id) = self.tabs.reopen() {
                    if let Some(summary) = self.find_chat(&id) { self.open_chat(summary); break; }
                }
                self.save_tabs();
            }
            Action::Next(forward) => { if let Some(id) = self.tabs.next(forward) { return self.tab_action(Action::Select(id)); } }
            Action::Menu(id) => {
                self.tabs.portal_menu_offset = None;
                if self.tabs.menu.as_ref() == Some(&id) {
                    self.tabs.menu = None;
                } else {
                    self.tabs.menu = Some(id.clone());
                    if self.artwork.is_some() {
                        return tabs::measure_portal_menu(id);
                    }
                }
            }
            Action::Hover(id) => {
                if let (Some(dragged), Some(target)) = (self.tabs.dragging.clone(), &id)
                    && self.tabs.hover.as_ref() != Some(target) && self.tabs.move_to(&dragged, target) { self.save_tabs(); }
                let hover_changed = self.tabs.hover != id;
                self.tabs.hover = id;
                if hover_changed && self.artwork.is_some() && let Some(menu) = self.tabs.menu.clone() {
                    return tabs::measure_portal_menu(menu);
                }
            }
            Action::Scroll(x) => self.tabs.scroll_x = x,
            Action::PortalScroll(x) => self.tabs.portal_scroll_x = x,
            Action::PortalMenuMeasured(id, x) => {
                if self.tabs.menu.as_ref() == Some(&id) {
                    self.tabs.portal_menu_offset = x;
                }
            }
            Action::Release => self.tabs.dragging = None,
            Action::Dismiss => self.tabs.menu = None,
        }
        Task::none()
    }
    /// Tab and Shift+Tab move between the text fields of a settings page.
    fn settings_tab(&self, event: &keyboard::Event, status: iced::event::Status, window: iced::window::Id) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Tab), modifiers, .. } = event else { return None };
        let plain = modifiers.is_empty() || *modifiers == keyboard::Modifiers::SHIFT;
        if self.webview.window != Some(window) || status == iced::event::Status::Captured || !plain || !self.settings_uncovered() { return None; }
        // A shortcut someone bound to Tab keeps it.
        if self.shortcuts.bindings().action_for_event(event, false).is_some() { return None; }
        Some(focus_order::step(!modifiers.shift()))
    }
    /// Handle Escape after top-level captures: close tray or usage stats, close an uncovered
    /// Settings page even when a settings text field captured the key (cancelling an inline gateway
    /// rename first), or fall back to portal/stop/chat navigation on an unhandled Escape.
    fn dispatch_escape(&mut self, event: &keyboard::Event, status: iced::event::Status, window: iced::window::Id) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Escape), modifiers, .. } = event else { return None };
        if self.tray.open { return Some(self.update(Message::Tray(tray::Action::Close))); }
        if self.usage_stats.dialog { return Some(self.update(Message::UsageStats(usage_stats::Action::Close))); }
        if matches!(self.screen, Screen::Provider | Screen::Import) {
            // Keep ignored events out of the global stop/chat fallback as well.
            if self.webview.window != Some(window) || !modifiers.is_empty() || !self.settings_uncovered() {
                return None;
            }
            if self.screen == Screen::Provider && self.settings_view == settings::View::Gateways && self.connections.is_renaming() {
                return Some(self.update(Message::Connection(connections::Action::RenameCancel)));
            }
            self.settings_navigation_open = false;
            self.screen = Screen::Chat;
            self.layout_menu = false;
            self.attach_menu = false;
            return Some(widget::operation::focus(COMPOSER_ID));
        }
        if self.screen == Screen::Cron {
            return self.escape_scheduled(*modifiers, window);
        }
        if let Some(task) = self.escape_chat_input(*modifiers, window) {
            return Some(task);
        }
        if status != iced::event::Status::Ignored { return None; }
        if self.artwork.is_some() && self.screen == Screen::Artifacts
            && let Some(message) = self.artifacts.portal_key(event) { return Some(self.update(Message::Artifacts(message))); }
        if self.can_stop() { return Some(self.update(Message::Stop)); }
        self.settings_navigation_open = false;
        self.screen = Screen::Chat;
        self.layout_menu = false;
        self.attach_menu = false;
        Some(Task::none())
    }
    /// Cancel an inline chat rename or close sidebar chat search on plain Escape in the main
    /// window, even when the text input captured the key, and return focus to the composer.
    fn escape_chat_input(&mut self, modifiers: keyboard::Modifiers, window: iced::window::Id) -> Option<Task<Message>> {
        if self.screen != Screen::Chat || (!self.chat_search && self.rename.is_none()) { return None; }
        if self.layout_menu || self.attach_menu || self.statusbar.menu.is_some() { return None; }
        if self.webview.window != Some(window) || !modifiers.is_empty() || !self.main_window_uncovered() { return None; }
        if self.rename.is_some() {
            self.rename = None;
            return Some(widget::operation::focus(COMPOSER_ID));
        }
        let _ = self.toggle_chat_search();
        Some(widget::operation::focus(COMPOSER_ID))
    }
    /// Handle plain Escape on the uncovered Routines screen (even when a form or search input
    /// captured the key): step back through dialogs, gallery, editor, or search before returning
    /// to Chat and focusing the composer.
    fn escape_scheduled(&mut self, modifiers: keyboard::Modifiers, window: iced::window::Id) -> Option<Task<Message>> {
        if self.webview.window != Some(window) || !modifiers.is_empty() || !self.main_window_uncovered() { return None; }
        if let Some(action) = self.scheduled.escape_action() {
            return Some(self.update(Message::Scheduled(action)));
        }
        self.screen = Screen::Chat;
        self.layout_menu = false;
        self.attach_menu = false;
        Some(widget::operation::focus(COMPOSER_ID))
    }
    /// Whether the main window has no modal, overlay, or floating input surface layered over it.
    fn main_window_uncovered(&self) -> bool {
        let covered = [
            self.commands.is_open(),
            self.models.picker,
            self.onboarding.open,
            self.tray.open,
            self.usage_stats.dialog,
            self.tls_prompt.is_some(),
            // The pane sends every key to the bot's own desktop.
            self.bot_screen.live_open(),
            // Keep the settings form inactive while a floating input surface is up.
            self.quick_entry.window.is_some(),
            self.hud.on,
        ];
        !covered.contains(&true)
    }
    /// A settings page with nothing layered over it.
    fn settings_uncovered(&self) -> bool {
        matches!(self.screen, Screen::Provider | Screen::Import) && self.main_window_uncovered()
    }
    /// ⌘W/Ctrl+W typed in `window`: the HUD leaves HUD mode, a repeat or a chord
    /// landing as focus arrives is swallowed, Quick Entry dismisses itself,
    /// and only the main window can close a chat tab.
    fn close_tab_key(&mut self, window: iced::window::Id, event: &keyboard::Event) -> Task<Message> {
        let repeated = matches!(event, keyboard::Event::KeyPressed { repeat: true, .. });
        let since_focus = self.key_clock.since_focus(window, std::time::Instant::now());
        let in_hud = self.hud.on && self.hud.window == Some(window);
        match window_keys::close_key_action(in_hud, repeated, since_focus) {
            window_keys::CloseKey::LeaveHud => self.update(Message::Hud(hud::Action::Toggle)),
            window_keys::CloseKey::Swallow => Task::none(),
            window_keys::CloseKey::CloseTab if self.quick_entry.window == Some(window) =>
                self.update(Message::QuickEntry(quick_entry::Action::Dismiss)),
            window_keys::CloseKey::CloseTab if self.webview.window != Some(window) => Task::none(),
            window_keys::CloseKey::CloseTab => self.current.as_ref().map(|current| current.id.clone())
                .map(|id| self.tab_action(tabs::Action::Close(id))).unwrap_or_else(Task::none),
        }
    }
    fn window_input(&mut self, window: iced::window::Id, input: window_keys::Input) -> Task<Message> {
        match input {
            window_keys::Input::Key(event, status) => self.dispatch_keyboard(event, status, window),
            window_keys::Input::Read => self.read_surface(window),
            window_keys::Input::Viewport => Task::none(),
            window_keys::Input::Focus(focused) => {
                if focused { self.key_clock.note_focus(window, std::time::Instant::now()); }
                accessibility::focus(window, focused);
                Task::none()
            }
        }
    }

    /// A key the command palette owns while it is open: its own toggle, then its list handler.
    fn palette_key(&mut self, event: &keyboard::Event, status: iced::event::Status, action: Option<shortcuts::Action>) -> Option<Task<Message>> {
        if !self.commands.is_open() { return None; }
        if action == Some(shortcuts::Action::Palette) { return Some(self.update(Message::OpenCommands)); }
        if status == iced::event::Status::Ignored && let Some(message) = commands::key_message(event) {
            return Some(self.update(Message::Commands(message)));
        }
        Some(Task::none())
    }
    /// Zoom in, zoom out or reset the UI scale from a keyboard shortcut.
    fn zoom_shortcut(&mut self, action: shortcuts::Action) -> Task<Message> {
        let zoom = match action {
            shortcuts::Action::ZoomIn => appearance::Action::Zoom(true),
            shortcuts::Action::ZoomOut => appearance::Action::Zoom(false),
            _ => appearance::Action::ZoomReset,
        };
        self.update(Message::Appearance(zoom))
    }
    fn focus_composer_shortcut(&mut self, event: &keyboard::Event) -> Task<Message> {
        if self.screen != Screen::Chat || self.layout_menu || self.attach_menu { return Task::none(); }
        if let keyboard::Event::KeyPressed { key: keyboard::Key::Character(character), modifiers, .. } = event
            && character.as_str() == "/" && modifiers.is_empty() {
            self.composer.perform(text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("/".into()))));
            if let Err(error) = self.save_draft() { self.error(error); }
        }
        widget::operation::focus(COMPOSER_ID)
    }
    fn dispatch_keyboard(&mut self, event: keyboard::Event, status: iced::event::Status, window: iced::window::Id) -> Task<Message> {
        self.modifiers = match &event { keyboard::Event::KeyPressed { modifiers, .. } | keyboard::Event::KeyReleased { modifiers, .. } | keyboard::Event::ModifiersChanged(modifiers) => *modifiers };
        if window_keys::floating_window_owns_input(window, self.quick_entry.window, self.overlays.pet, self.overlays.wake) {
            let close = self.shortcuts.bindings().action_for_event(&event, false) == Some(shortcuts::Action::CloseTab);
            return if close { self.close_tab_key(window, &event) } else { Task::none() };
        }
        if self.shortcuts.is_capturing() { return self.shortcuts.update(shortcuts::Message::Capture(event)).map(Message::Shortcuts); }
        if self.vault.has_dialog() && matches!(&event, keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Escape), .. }) { return profiles::with_owner(self, |app| vault::update(app, vault::Message::Cancel)); }
        if onboarding::unobstructed(self) && matches!(&event, keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Escape), .. }) { return onboarding::escape(self, event); }
        if (self.voice.recording || self.voice.authorizing || self.voice.finishing) && matches!(&event, keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Escape), .. }) {
            if status == iced::event::Status::Ignored { return self.voice_update(voice::Action::CancelRecord); }
            return Task::none();
        }
        if let Some(task)=reasoning::keyboard(self,&event).or_else(||self.settings_tab(&event,status,window)){return task;}
        if self.models.picker && matches!(&event, keyboard::Event::KeyPressed { key: keyboard::Key::Named(keyboard::key::Named::Escape), .. }) { return self.close_model_picker(); }
        let action = self.shortcuts.bindings().action_for_event(&event, status == iced::event::Status::Captured);
        if let Some(task) = self.palette_key(&event, status, action) { return task; }
        if let Some(action) = action {
            use shortcuts::Action;
            return match action {
                Action::Palette => self.update(Message::OpenCommands),
                Action::Shortcuts => self.update(Message::SettingsView(settings::View::Shortcuts)),
                Action::Models => self.update(Message::Models(models::Action::Open)),
                Action::NewSession => self.update(Message::NewChat),
                Action::NewTab => self.update(Message::NewChat),
                Action::NextSession => self.tab_action(tabs::Action::Next(true)),
                Action::PreviousSession => self.tab_action(tabs::Action::Next(false)),
                Action::CloseTab => return self.close_tab_key(window, &event),
                Action::ReopenTab => self.tab_action(tabs::Action::Reopen),
                Action::Settings => self.update(Message::Navigate(Screen::Provider)),
                Action::Capabilities => self.update(Message::Navigate(Screen::Tools)),
                Action::Artifacts => self.update(Message::Navigate(Screen::Artifacts)),
                Action::Sidebar => self.update(Message::ToggleSidebar),
                Action::Review => self.update(Message::Navigate(Screen::Git)),
                Action::Files => self.update(Message::Navigate(Screen::Files)),
                Action::Terminal => self.update(Message::Navigate(Screen::Terminal)),
                Action::NewTerminal => self.palette_command(commands::Command::NewTerminal),
                Action::ApprovePending => self.answer_pending_approval(true, window, &event),
                Action::DenyPending => self.answer_pending_approval(false, window, &event),
                Action::ToggleStatusbar=>self.update(Message::Statusbar(statusbar::Action::ToggleVisible)),
                Action::Hud=>self.update(Message::Hud(hud::Action::Toggle)),
            Action::FlipPanes => self.update(Message::FlipPanes),
                Action::ZoomIn | Action::ZoomOut | Action::ZoomReset => self.zoom_shortcut(action),
                Action::OpenFolder => self.palette_command(commands::Command::OpenFolder),
                Action::PinSession => self.current.as_ref().map(|current| current.id.clone()).map(|id| self.update(Message::TogglePin(id))).unwrap_or_else(Task::none),
                Action::ArchiveSession | Action::UndoArchive => archive_undo::shortcut(self, action),
                Action::SearchSessions => { self.sidebar_open = true; self.chat_search = true; widget::operation::focus("mercury-session-search") }
                Action::FocusComposer => self.focus_composer_shortcut(&event),
            };
        }
        if let Some(task) = self.dispatch_escape(&event, status, window) { return task; }
        // The portal Library's open image: the arrows walk the images.
        if status == iced::event::Status::Ignored && self.artwork.is_some() && self.screen == Screen::Artifacts
            && let Some(message) = self.artifacts.portal_key(&event) { return self.update(Message::Artifacts(message)); }
        if status == iced::event::Status::Ignored && let keyboard::Event::KeyPressed { key, modifiers, .. } = event
            && modifiers.command() && modifiers.shift() && matches!(key.as_ref(), keyboard::Key::Character("k" | "K"))
        {
            return self.update(Message::QueueResume);
        }
        Task::none()
    }
    /// Voice stays live. Batch text when the chat is hidden or behind the model picker.
    fn stream_pacing_mode(&self) -> stream_pacing::Mode {
        if self.voice.conversation || (self.voice.recording && !self.voice.wake_listening) || self.voice.speaking.is_some() {
            stream_pacing::Mode::LiveVoice
        } else if !self.chat_mounted() || self.minimized || self.models.picker {
            stream_pacing::Mode::Hidden
        } else {
            stream_pacing::Mode::Visible
        }
    }
    /// Every update, then keep the native HTML preview in line with the UI.
    fn update_synced(&mut self, message: Message) -> Task<Message> {
        if let Message::WindowInput(id, window_keys::Input::Read) = message { return self.read_surface(id); }
        if let Message::WindowInput(id, window_keys::Input::Viewport) = message {
            if self.webview.window == Some(id) { accessibility::changed(|id| self.read_surface(id)); }
            return Task::none();
        }
        let bounds = matches!(message, Message::WebviewBounds(_) | Message::WindowId(_));
        let now = if let Message::Motion(event) = message { self.reveal.update(event) } else { std::time::Instant::now() };
        let task = self.update(message);
        #[cfg(feature = "ui-test")]
        let task = journey::observe(self, task);
        let stream_mode = self.stream_pacing_mode();
        self.stream_mode.send_if_modified(|old| {
            if *old == stream_mode { return false; }
            *old = stream_mode;
            true
        });
        self.reveal.sync(self.floating_surface(), now);
        accessibility::changed(|id| self.read_surface(id));
        if bounds { return task; }
        let wake = overlays::sync_wake(self);
        Task::batch([task, self.sync_webview(), wake])
    }
    /// Recompute the system tone from the KDE scheme, falling back to the last
    /// mode the portal reported.
    fn apply_system_dark(&mut self) {
        self.system_dark = appearance::system_dark(self.portal_dark);
        self.dark = self.appearance.preferences.dark(self.system_dark);
    }
    fn sync_webview(&mut self) -> Task<Message> {
        // Hidden unless the Artifacts preview is on screen and nothing covers it.
        let covered = self.commands.is_open() || self.models.picker || self.onboarding.open || self.statusbar.menu.is_some()
            || self.layout_menu || self.attach_menu || self.reasoning.anchor.is_some();
        let file = match self.screen {
            _ if covered => None,
            Screen::Artifacts => self.artifacts.html_preview(),
            Screen::PluginPage => self.plugin_page.as_ref().map(|(_, file)| file.clone()),
            _ => None,
        };
        #[cfg(debug_assertions)]
        if mercury_engine::environment::var_os("MERCURY_WEBVIEW_TRACE").is_some() {
            eprintln!("cover: screen={:?} commands={} picker={} onboarding={} statusbar={} layout={} attach={} reasoning={} html={:?}", self.screen, self.commands.is_open(), self.models.picker,
                self.onboarding.open, self.statusbar.menu.is_some(), self.layout_menu, self.attach_menu, self.reasoning.anchor.is_some(), self.artifacts.trace());
        }
        let background = ui::palette(self.dark).background;
        let scale = self.appearance.preferences.ui_scale as f32 / 100.0;
        let revision = if self.screen == Screen::Artifacts { self.artifacts.preview_generation() } else { 0 };
        self.webview.sync(file, revision, background, scale, Message::WebviewBounds)
    }
    fn update(&mut self, message: Message) -> Task<Message> {
        self.retire_stale_project_folder();
        let edits_settings = matches!(&message,
            Message::ChoosePortal(_) | Message::BaseUrl(_) | Message::Model(_) | Message::ApiKey(_)
            | Message::Models(models::Action::Select(..) | models::Action::Preset(_) | models::Action::UseEndpoint(_)
                | models::Action::CliproxyApi(_)
                | models::Action::SaveEndpoint | models::Action::ApplyProvider(_) | models::Action::SaveOptions | models::Action::ResetOptions)
            | Message::Reasoning(reasoning::Action::Pick(_) | reasoning::Action::Fast | reasoning::Action::Toggle)
            | Message::Account(accounts::Action::Use(_)) | Message::SaveProvider);
        if self.chat.held.applying && edits_settings {
            self.note(tr("Wait for your new chat settings to apply before changing them again."));
            return Task::none();
        }
        if self.chat.submitting && edits_settings {
            self.note(tr("Wait for the message to be acknowledged before changing chat settings."));
            return Task::none();
        }
        let before = (self.config.kind, self.config.base_url.clone(), self.config.model.clone(), self.config.api_key.clone(), self.config.cliproxyapi.clone(), serde_json::json!(self.models.options));
        let draft_edit = matches!(&message, Message::BaseUrl(_) | Message::Model(_) | Message::ApiKey(_)
            | Message::Models(models::Action::CliproxyApi(_)));
        let endpoint_draft = self.endpoint_draft(&message);
        let commit = matches!(&message, Message::SaveProvider | Message::Models(models::Action::SaveEndpoint | models::Action::ApplyProvider(_)));
        let remote_form = match &message {
            Message::Models(models::Action::SaveOptions) => Some(false),
            Message::Models(models::Action::ResetOptions) => Some(true),
            _ => None,
        };
        let alert=notifications::on_event(self,&message);
        if self.hud.on && matches!(&message, Message::Edit(_) | Message::Send | Message::Gateway(..)) { self.hud.touch(); }
        if matches!(&message,Message::Models(models::Action::Disconnected(_))|Message::PortalStart){self.billing.clear();}
        #[cfg(feature = "prompt-history")]
        let refresh_recall = profile_settings::refresh_recall(&message);
        let work = self.update_inner(message);
        #[cfg(feature = "prompt-history")]
        let work = Task::batch([work, profile_settings::sync_recall(self, refresh_recall)]);
        let drafting = self.settle_endpoint_draft(endpoint_draft);
        accounts::sign_in::retain_local(self);
        let after = (self.config.kind, self.config.base_url.clone(), self.config.model.clone(), self.config.api_key.clone(), self.config.cliproxyapi.clone(), serde_json::json!(self.models.options));
        let changed = before != after;
        if changed { self.chat.settings_explicit = true; }
        let settings = if self.chat.is_remote() {
            if let Some(reset) = remote_form && !self.running && self.models.error.is_none() {
                // The form edits user preferences. The remote model owns its provider group and
                // the wire format flags that the local model form may recalculate when saving.
                let mut edits: serde_json::Map<String, serde_json::Value> =
                    ["temperature", "max_output_tokens", "reasoning_effort"].into_iter()
                        .filter(|key| reset || before.5[*key] != after.5[*key])
                        .map(|key| (key.to_owned(), after.5[key].clone()))
                        .collect();
                if reset {
                    edits.insert("fast".into(), serde_json::Value::Bool(false));
                }
                self.sync_selected_settings(Some(edits))
            } else {
                Task::none()
            }
        } else if (changed && !draft_edit && !drafting) || commit {
            if self.running { self.hold_local_settings() } else { self.sync_selected_settings(None) }
        } else {
            Task::none()
        };
        let held = self.apply_held_settings();
        let queued = std::mem::take(&mut self.chat.tasks);
        Task::batch([alert, work, settings, held, Task::batch(queued)])
    }
    fn remote_routines(&self) -> bool {
        self.connections.config.mode != connections::Mode::Local || self.chat.is_remote()
    }

    fn inbox_connection(&self) -> Option<Arc<remote::Connection>> {
        let root = self.library.as_ref()?.root();
        let route = remote::Route::selected(root, &self.connections).ok()?;
        self.chat.connection().filter(|c| c.route.view_key().is_some() && c.matches(root, &route))
    }

    fn open_routines(&mut self) -> Task<Message> {
        if self.remote_routines() {
            return self.inbox_action(scheduled::RemoteAction::Refresh);
        }
        let profile = self.library.as_ref().map(|library| library.root().to_path_buf());
        Task::batch([self.scheduled.reset(profile, self.workspace()).map(Message::Scheduled),
            self.scheduled.update(scheduled::Action::Refresh, self.config.clone()).map(Message::Scheduled)])
    }

    fn remote_schedule(&mut self, action: scheduled::Action) -> Task<Message> {
        use scheduled::Action::*;
        match action {
            Remote(action) => return self.inbox_action(action),
            Triggered(job, request, result) => { let _ = self.scheduled.acknowledge_trigger(&job, &request, result); }
            Tick | Redraw | Opened(..) | Loaded(..) | Saved(..) | Changed(..) =>
                return self.scheduled.update(action, self.config.clone()).map(Message::Scheduled),
            _ => {}
        }
        Task::none()
    }

    fn local_schedule(&mut self, action: scheduled::Action) -> Task<Message> {
        use scheduled::Action::{InboxRun, InboxSelect};
        if self.screen != Screen::Cron && matches!(action, InboxRun(..) | InboxSelect(..)) {
            return Task::none();
        }
        self.scheduled.update(action, self.config.clone()).map(Message::Scheduled)
    }

    fn open_local_result(&mut self, id: &str, inbox: Option<(u64, String)>) {
        if self.remote_routines() { return; }
        if let Some((scope, item)) = inbox
            && (self.screen != Screen::Cron || !self.scheduled.inbox_chat(scope, &item, id))
        {
            return;
        }
        if self.running { self.note(tr("Stop the current response before opening another session.")); }
        else if let Some(library) = &self.library && let Ok(summary) = library.session(id) { self.open_chat(summary); }
    }

    fn cron_action(&mut self, action: CronUi) -> Task<Message> {
        let ui = &mut self.cron_ui;
        let scheduled = match action {
            CronUi::Toggle => { ui.open = !ui.open; None }
            CronUi::More => { ui.visible += 10; None }
            CronUi::Hover(id) => { ui.hover = id; None }
            CronUi::Peek(id) => { ui.menu = None; ui.peek = if ui.peek.as_ref() == Some(&id) { None } else { Some(id) }; None }
            CronUi::Menu(id) => { ui.menu = if ui.menu.as_ref() == Some(&id) { None } else { Some(id) }; None }
            CronUi::Trigger(id) => { ui.menu = None; Some(scheduled::Action::Trigger(id)) }
            CronUi::Pause(id, pause) => { ui.menu = None; Some(if pause { scheduled::Action::Pause(id) } else { scheduled::Action::Resume(id) }) }
            CronUi::Manage(id) => { ui.menu = None; self.screen = Screen::Cron; Some(scheduled::Action::Select(id)) }
            CronUi::Delete(id) => { ui.menu = None; self.screen = Screen::Cron; Some(scheduled::Action::Delete(id)) }
        };
        scheduled.map_or_else(Task::none, |action| self.update(Message::Scheduled(action)))
    }

    fn inbox_action(&mut self, action: scheduled::RemoteAction) -> Task<Message> {
        if !self.remote_routines() { return Task::none(); }
        let connection = self.inbox_connection();
        use scheduled::RemoteAction::{Chat, Located};
        let (token, id, found) = match action {
            Chat(token, id) => (token, id, None),
            Located(token, epoch, id, result) if epoch == self.run_id => (token, id, Some(result)),
            _ => return self.scheduled.remote.update(connection, action).map(|a| Message::Scheduled(scheduled::Action::Remote(a))),
        };
        let Some(conn) = connection.filter(|c| self.scheduled.remote.matches(c)) else { return Task::none() };
        if self.screen != Screen::Cron || !self.scheduled.remote.chat(token, &id) { return Task::none(); }
        if self.running { self.note(tr("Stop the current response before opening another session.")); return Task::none(); }
        if self.draft_files.pending > 0 { self.note(tr("Wait for the attachment to finish before opening another chat.")); return Task::none(); }
        let epoch = self.run_id;
        match found {
            None => {
                let request = self.scheduled.remote.start_lookup();
                return Task::perform(remote::inbox::locate(conn, id.clone()), move |result|
                    Message::Scheduled(scheduled::Action::Remote(Located(request, epoch, id.clone(), result))));
            }
            Some(Err(error)) => self.error(error),
            Some(Ok(page)) => self.open_inbox_chat(&conn, &id, &page),
        }
        Task::none()
    }

    fn chat_mounted(&self) -> bool {
        matches!(
            self.screen,
            Screen::Chat | Screen::Workspaces | Screen::About | Screen::CommandCenter | Screen::Agents | Screen::Cron
        )
    }
    fn chat_layout_key(&self) -> (Screen, bool, bool, Option<RightPane>, bool, bool, bool, Option<iced::window::Id>) {
        (
            self.screen,
            self.sidebar_open,
            self.flipped,
            self.right_pane,
            self.files.preview_view().is_some(),
            self.layout_menu,
            self.hud.on,
            self.hud.window,
        )
    }
    fn hud_transcript_active(&self) -> bool {
        self.hud.on && self.hud.window.is_some()
    }
    fn schedule_chat_scroll_restore(&mut self) -> Task<Message> {
        self.pending_scroll_restore = true;
        self.scroll_restore_epoch = self.scroll_restore_epoch.wrapping_add(1);
        let epoch = self.scroll_restore_epoch;
        Task::perform(async { tokio::task::yield_now().await; }, move |_| Message::RestoreChatScroll(epoch))
    }
    fn finish_chat_scroll_restore(epoch: u64) -> Task<Message> {
        Task::perform(async { tokio::task::yield_now().await; }, move |_| Message::FinishChatScrollRestore(epoch))
    }
    fn restore_chat_scroll(&mut self, epoch: u64) -> Task<Message> {
        if epoch != self.scroll_restore_epoch {
            return Task::none();
        }
        if !self.chat_mounted() {
            self.pending_scroll_restore = false;
            return Task::none();
        }
        let hud = self.hud_transcript_active();
        let scroll_id = chat_scroll::scroll_id(hud);
        if self.follow_stream {
            widget::operation::snap_to_end(scroll_id).chain(Self::finish_chat_scroll_restore(epoch))
        } else if let Some(anchor) = self.chat_anchor {
            chat_scroll::resolve_anchor(hud, anchor, self.chat_scroll)
                .map(move |offset| Message::ApplyChatScroll(epoch, hud, offset))
        } else if let Some(offset) = self.chat_scroll {
            widget::operation::scroll_to(scroll_id, offset).chain(Self::finish_chat_scroll_restore(epoch))
        } else {
            self.pending_scroll_restore = false;
            Task::none()
        }
    }
    fn update_inner(&mut self, message: Message) -> Task<Message> {
        let before_layout = self.chat_layout_key();
        let task = self.update_message(message);
        if self.screen != Screen::Provider || self.settings_view != settings::View::Vault { self.vault.dismiss(); }
        if self.commands.is_open() { self.refresh_palette_context(); }
        if self.chat_mounted() && self.chat_layout_key() != before_layout {
            let restore = self.schedule_chat_scroll_restore();
            return Task::batch([task, restore]);
        }
        task
    }
    fn focus_commands(&mut self) -> Task<Message> {
        if self.commands.is_open() { self.commands.focus().map(Message::Commands) } else { Task::none() }
    }

    fn prepare_navigation(&mut self) {
        self.shortcuts.cancel_capture();
        self.settings_navigation_open = false;
        self.rename = None; self.attach_menu = false; self.layout_menu = false;
    }

    fn statusbar_action(&mut self, action: statusbar::Action) -> Task<Message> {
        use statusbar::{Action, Menu, plan_allowance};
        if let Action::Allowance(action) = action { return self.allowance_action(action); }
        let compact = matches!(action, Action::Compact);
        let opens = matches!(action, Action::Context | Action::Resources);
        if let Err(error) = self.statusbar.update(action, self.library.as_ref().map(|library| library.root())) {
            self.error(crate::tr_format!("Could not save status bar layout: {error}", "无法保存状态栏布局：{error}", "無法儲存狀態列版面：{error}"));
        }
        if compact { return slash::run(self, "/compress").unwrap_or_else(|| self.submit_gateway("/compress".into())); }
        match self.statusbar.menu {
            Some(Menu::Context) if opens => self.allowance_action(plan_allowance::Action::Check),
            Some(Menu::Resources) if opens => Task::perform(
                async { tokio::task::spawn_blocking(statusbar::sample_gpu).await.ok().flatten() },
                |gpu| Message::Statusbar(Action::Gpu(gpu)),
            ),
            _ => Task::none(),
        }
    }
    /// Whether this chat's provider has a ChatGPT plan to show.
    fn has_plan(&self) -> bool {
        let config = self.composer_config();
        mercury_engine::accounts::plan_allowance::applies(&config.base_url, &config.api_key)
    }
    fn local_plan_account(&self) -> Option<String> {
        (self.has_plan() && !self.chat.is_remote()).then(mercury_engine::accounts::plan_allowance::account).flatten()
    }

    fn accept_plan_limit(&mut self, frame: &serde_json::Value) {
        if self.chat.is_remote() || crate::remote::frame_generation(frame, self.chat.generation) < self.chat.generation { return; }
        if let Ok(limit) = serde_json::from_value(frame["payload"].clone()) {
            let account = self.local_plan_account();
            self.statusbar.allowance.turn_limit(limit, account.as_deref());
        }
    }

    /// Check the plan allowance or take an answer. This never changes the provider or buys anything.
    fn allowance_action(&mut self, action: statusbar::plan_allowance::Action) -> Task<Message> {
        use mercury_engine::accounts::plan_allowance::read;
        use statusbar::plan_allowance;
        let account = self.local_plan_account();
        let state = &mut self.statusbar.allowance;
        let request = match action {
            plan_allowance::Action::Check => state.begin(account.as_deref()),
            plan_allowance::Action::Checked(request, answer) => {
                state.settle(request, answer, account.as_deref());
                None
            }
        };
        let Some(request) = request else { return Task::none() };
        Task::perform(async { read().await.map_err(|error| error.to_string()) }, move |answer|
            Message::Statusbar(statusbar::Action::Allowance(plan_allowance::Action::Checked(request, answer))))
    }
    fn update_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tab(action) => return self.tab_action(action),
            Message::WindowInput(window, input) => return self.window_input(window, input),
            Message::FocusCommands => return self.focus_commands(),
            Message::Shortcuts(message) => return self.shortcuts.update(message).map(Message::Shortcuts),
            Message::Vault(message) => return profiles::with_owner(self, |app| vault::update(app, message)),
            Message::OpenCommands => {
                self.message_menu = None;
                if self.commands.is_open() { self.commands.close(); return widget::operation::focus(COMPOSER_ID); }
                self.models.picker = false; self.models.return_focus = None;
                self.layout_menu = false; self.attach_menu = false; self.session_menu = None; self.session_filter_menu = false;
                self.refresh_palette_context();
                return self.commands.open().map(Message::Commands);
            }
            Message::Commands(message) => {
                self.refresh_palette_context();
                let was_open = self.commands.is_open();
                let (task, action) = self.commands.update(message);
                let effect = action.map(|command| self.palette_command(command)).unwrap_or_else(Task::none);
                let restore_composer = commands::restore_composer(was_open, self.commands.is_open(), action);
                let work = Task::batch([task.map(Message::Commands), effect, if restore_composer { widget::operation::focus(COMPOSER_ID) } else { Task::none() }]);
                return if self.commands.is_open() { Task::batch([work, Task::perform(async { tokio::task::yield_now().await; }, |_| Message::FocusCommands)]) } else { work };
            }
            Message::Edit(_) if self.reasoning.anchor.is_some()=>return Task::none(),
            Message::Edit(action) => {
                let was_slash = self.composer.text().trim_start().starts_with('/');
                let changed = action.is_edit(); self.composer.perform(action);
                if changed {
                    self.slash.index = 0;
                    let entered_slash = !was_slash && self.composer.text().trim_start().starts_with('/');
                    self.draft_revision=self.draft_revision.wrapping_add(1);
                    if !self.draft_save_pending { self.draft_save_pending=true; return Task::batch([self.draft_timer(), if entered_slash { slash::refresh(self) } else { Task::none() }]); }
                    if entered_slash { return slash::refresh(self); }
                }
            }
            Message::IntroSize(size) => self.intro_width=size.width,
            Message::ToggleBackdrop => {
                let new=!self.backdrop;
                let saved=Session::default_dir().map_err(|e|e.to_string()).and_then(|dir|backdrop::save(&dir,new));
                if let Err(error)=saved { self.error(error); return Task::none(); }
                self.backdrop=new;
                if new && self.backdrop_image.is_none(){return Self::load_backdrop();}
            }
            Message::BackdropLoaded(result)=>match result { Ok(image)=>self.backdrop_image=Some(image),Err(e)=>self.error(e) },
            Message::DraftIdle(revision)=>{
                if revision!=self.draft_revision { return self.draft_timer(); }
                self.draft_save_pending=false;
                if let Err(error)=self.save_draft(){self.error(crate::tr_format!("Could not save your draft: {error}", "无法保存草稿：{error}", "無法儲存草稿：{error}"));}
            }
            Message::Attachment(action) => return self.attachment_action(action),
            Message::Send => return self.send(),
            Message::RetryConnection => return self.retry_chat_connection(),
            Message::Gateway(epoch, update) => { if epoch == self.run_id { return self.gateway_update(update); } }
            Message::GatewayListing(event) => return self.update_listing(event),
            Message::MachineChats(event) => return self.machine_event(event),
            Message::ApprovalResult(reply) => return self.finish_approval(reply),
            Message::Goal(action) => return self.update_goal(action),
            Message::GatewayPolicy(route, withdrawn) => {
                teams::invalidate(self, &route);
                let selected = route.view_key().is_some_and(|key| self.chat.route_key().as_deref()==Some(key.as_str()));
                if selected { self.bots.clear_remote(); }
                let policy=self.gateway_policy(route, withdrawn);
                let roster=if selected && !withdrawn && self.bots.roster && self.chat.is_remote() { bots::update_remote(self,bots::Action::RemoteRefresh) } else { Task::none() };
                return Task::batch([policy,roster]);
            }
            Message::GatewayOffline(source) => return self.gateway_offline(source),
            Message::Teams(action) => return teams::update(self, action),
            Message::GatewayScope(scope) => return self.select_gateway_scope(scope),
            Message::GatewayQueue(sid, id, resume) => return self.change_pending(sid, id, resume),
            Message::Stop => return self.interrupt_gateway(),
            Message::Approve(prompt, generation, approved) => {
                return self.answer_gateway(prompt, generation, approved);
            }
            Message::NewChat if !self.running => { self.banner = None; self.create_chat(); return widget::operation::focus(COMPOSER_ID); }
            Message::SelectChat(id) => {
                if self.modifiers.shift() { return self.update(Message::TogglePin(id)); }
                self.fresh_draft = false;
                self.session_menu = None;
                if self.current.as_ref().is_some_and(|current| current.id == id) {
                    self.screen = Screen::Chat;
                    self.fresh_draft = self.current.as_ref().is_some_and(|summary| tabs::draft_surface(summary, &self.history));
                    self.refresh_archived_availability();
                }
                else if let Some(summary) = self.find_chat(&id) {
                    self.banner = None; self.open_chat(summary);
                }
                return widget::operation::snap_to_end(SCROLL_ID);
            }
            Message::NewChat => {},
            Message::Search(value) => self.search_chats(value),
            Message::CommandSearch(value) => self.command_search = value,
            Message::CommandSource(source) => self.command_source = source,
            Message::CommandRefresh => self.refresh_command_center(),
            Message::CommandOpenSession(id) => {
                if self.current.as_ref().is_some_and(|current| current.id == id) { self.screen = Screen::Chat; }
                else if self.running { self.command_error = Some(tr("Stop the current response before switching sessions.").into()); }
                else if self.chat.is_remote() {
                    if let Some(summary) = self.find_chat(&id) { self.open_chat(summary); }
                } else if let Some(library) = &self.library {
                    match library.session(&id) {
                        Ok(summary) => { self.banner = None; self.open_chat(summary); }
                        Err(error) => self.command_error = Some(crate::tr_format!("Could not open that session: {error:#}", "无法打开会话：{error:#}", "無法開啟工作階段：{error:#}")),
                    }
                }
                return widget::operation::snap_to_end(SCROLL_ID);
            }
            Message::SessionMenu(id) => {
                self.message_menu = None;
                self.session_menu = if self.session_menu.as_ref() == Some(&id) { None } else { Some(id) };
                self.session_filter_menu = false;
            }
            Message::MessageMenu(epoch, turn, entry) if epoch == self.run_id => {
                self.session_menu = None;
                self.composer_menu = false;
                let target = (epoch, turn, entry);
                self.message_menu = if self.message_menu == Some(target) { None } else { Some(target) };
            }
            Message::Resend(epoch, turn) if epoch == self.run_id => {
                self.message_menu = None;
                return self.resend_turn(turn);
            }
            Message::MessageMenu(..) | Message::Resend(..) => {}
            Message::ComposerMenu => {
                self.message_menu = None;
                self.composer_menu = !self.composer_menu;
            }
            Message::ComposerCopy => {
                self.composer_menu = false;
                if let Some(selection) = self.composer.selection() { return iced::clipboard::write(selection); }
            }
            Message::ComposerCut => {
                self.composer_menu = false;
                if let Some(selection) = self.composer.selection() {
                    let edit = self.update_inner(Message::Edit(text_editor::Action::Edit(text_editor::Edit::Delete)));
                    return Task::batch([edit, iced::clipboard::write(selection)]);
                }
            }
            Message::ComposerSelectAll => {
                self.composer_menu = false;
                self.composer.perform(text_editor::Action::SelectAll);
                return widget::operation::focus(COMPOSER_ID);
            }
            // The menu's Paste falls back to text; the Ctrl+V listener does not, because the text
            // editor already pasted the text itself and a second paste would duplicate it.
            Message::ComposerPaste => return self.paste_clipboard(true),
            Message::PasteImageCheck(window) => {
                // The composer is the only input that takes an image. iced 0.14 exposes no query for
                // the focused widget, so the guard reads the inputs that can sit in front of it: the
                // sidebar's search and the rename field keep Ctrl+V as the text editor's paste.
                if self.webview.window != Some(window) || self.current.is_none()
                    || self.screen != Screen::Chat || self.chat_search || self.rename.is_some()
                {
                    return Task::none();
                }
                return self.paste_clipboard(false);
            }
            Message::PastedImage(epoch, draft, _, Ok(Some(path))) if epoch == self.run_id && draft == self.draft_epoch => {
                return self.attachment_action(attachments::Action::Pasted(path));
            }
            Message::PastedImage(epoch, draft, true, Ok(None)) if epoch == self.run_id && draft == self.draft_epoch => {
                // No image on the clipboard: the menu's Paste inserts its text.
                return iced::clipboard::read().map(move |contents| Message::PasteIntoComposer(epoch, draft, contents));
            }
            Message::PastedImage(.., Ok(Some(path))) => {
                // The chat or draft moved on before the clipboard came back: drop the copy it wrote.
                let _ = std::fs::remove_file(path);
            }
            Message::PastedImage(..) => {}
            Message::PasteIntoComposer(epoch, draft, Some(contents)) if epoch == self.run_id && draft == self.draft_epoch => {
                let edit = self.update_inner(Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new(contents)))));
                return Task::batch([edit, widget::operation::focus(COMPOSER_ID)]);
            }
            Message::PasteIntoComposer(..) => {}
            Message::ToggleSessionFilter => { self.session_filter_menu = !self.session_filter_menu; self.session_menu = None; }
            Message::ToggleAgentsMenu => { self.agents_menu = !self.agents_menu; self.session_menu = None; self.session_filter_menu = false; }
            Message::PickAgent(profile) => {
                self.agents_menu = false;
                if self.connections.stock_profile() != profile {
                    if self.draft_files.pending > 0 {
                        self.note(tr("Wait for the attachment to finish before switching agents."));
                        return Task::none();
                    }
                    self.connections.select_agent(&profile);
                    self.refresh_gateway_route();
                }
            }
            Message::ToggleThinking(turn, entry) => {
                if !self.thinking_open.remove(&(turn, entry)) { self.thinking_open.insert((turn, entry)); }
            }
            Message::ArchiveFilter(filter) => { self.archive_filter = filter; self.session_filter_menu = false; self.refresh_sessions(); }
            Message::SessionOrder(order) => { self.session_order = order; self.session_filter_menu = false; }
            Message::TogglePin(id) => {
                if let Some(summary) = self.find_chat(&id) {
                    if summary.source == SessionSource::Native {
                        match self.set_gateway_pin(id.clone(), !summary.pinned) {
                            Ok(task) => return task,
                            Err(error) => self.error(error),
                        }
                    } else if let Some(library) = &self.library {
                        match library.set_pinned(&id, !summary.pinned) {
                            Ok(updated) => {
                                if self.current.as_ref().is_some_and(|current| current.id == id) { self.current = Some(updated); }
                                self.session_menu = None; self.refresh_sessions();
                            }
                            Err(error) => self.error(crate::tr_format!("Could not update session pin: {error:#}", "无法更改置顶状态：{error:#}", "無法變更釘選狀態：{error:#}")),
                        }
                    }
                }
            }
            Message::PinDrag(PinDrag::Start(id)) => {
                if !self.chat.is_remote() {
                    self.pin_drag = Some(PinReorder { id, target: None, epoch: self.run_id });
                }
            }
            Message::PinDrag(PinDrag::Over(target)) => {
                if let Some(drag) = &mut self.pin_drag { drag.target = Some(target); }
            }
            Message::PinDrag(PinDrag::Leave(target)) => {
                if let Some(drag) = &mut self.pin_drag && drag.target.as_ref() == Some(&target) {
                    drag.target = None;
                }
            }
            Message::PinDrag(PinDrag::Drop) => {
                let Some(PinReorder { id, target: Some(slot), epoch }) = self.pin_drag.take() else { return Task::none() };
                if epoch != self.run_id || self.chat.is_remote() { return Task::none(); }
                let before = match slot { PinSlot::Before(before) if before == id => return Task::none(), PinSlot::Before(before) => Some(before), PinSlot::End => None };
                let native = self.find_chat(&id).is_some_and(|summary| summary.source == SessionSource::Native);
                if native {
                    match self.chat_connection() {
                        Ok(conn) => return Task::perform(async move {
                            conn.request("catalog.session.move_pin", serde_json::json!({"session_id": id, "before_session_id": before})).await
                        }, move |result| Message::PinMoved(epoch, result)),
                        Err(error) => self.error(error),
                    }
                } else if let Some(library) = &self.library {
                    match library.move_pinned(&id, before.as_deref()) {
                        Ok(()) => self.refresh_sessions(),
                        Err(error) => self.error(crate::tr_format!("Could not move the pin: {error:#}", "无法移动置顶项：{error:#}", "無法移動釘選項目：{error:#}")),
                    }
                }
            }
            Message::FreeTier(action) => return free_tier::update(self, action),
            Message::PinMoved(epoch, result) if epoch == self.run_id => match result {
                Ok(_) => self.refresh_sessions(),
                Err(error) => self.error(crate::tr_format!("Could not move the pin: {error}", "无法移动置顶项：{error}", "無法移動釘選項目：{error}")),
            },
            Message::CatalogPinned(epoch, id, pinned, result) if epoch == self.run_id => match result {
                Ok(_) => {
                    if let Some(current) = self.current.as_mut().filter(|current| current.id == id) {
                        current.pinned = pinned;
                    }
                    self.session_menu = None;
                    self.refresh_sessions();
                }
                Err(error) => self.error(crate::tr_format!("Could not update session pin: {error}", "无法更改置顶状态：{error}", "無法變更釘選狀態：{error}")),
            },
            Message::UndoArchive(id) => return archive_undo::undo(self, &id),
            Message::ArchiveUndoDone(token, result) => archive_undo::finished(self, &token, result),
            Message::ArchiveSession(id, archived) => return archive_undo::archive(self, id, archived),
            Message::CatalogSessionChanged(epoch, id, archived, result) if epoch == self.run_id => {
                archive_undo::changed(self, epoch, id, archived, result);
            },
            Message::CatalogPinned(..) | Message::CatalogSessionChanged(..) | Message::PinMoved(..) => {},
            Message::RenameFor(id) => {
                if !self.running && let Some(summary) = self.find_chat(&id) {
                    self.open_chat(summary); self.rename = self.current.as_ref().map(|summary| summary.title.clone()); self.session_menu = None;
                }
            }
            Message::Navigate(Screen::About)=>return self.update(Message::SettingsView(settings::View::About)),
            Message::Navigate(screen) if self.hud.on && screen != Screen::Chat => {
                // A full page needs the app window: leave the HUD, then go there.
                let window = self.webview.window; let busy = self.running || !self.approvals.is_empty();
                let leave = self.hud.update(window, busy, hud::Action::Toggle, Message::Hud);
                return Task::batch([leave, Task::done(Message::Navigate(screen))]);
            }
            Message::Navigate(screen) => {
                self.prepare_navigation();
                if screen == Screen::Webhooks { let _ = webhooks::update(self, webhooks::Action::Refresh); }
                if screen == Screen::Profiles { let _ = profiles::update(self, profiles::Action::Refresh); }
                if screen == Screen::Starmap { let _ = starmap::update(self, starmap::Action::Refresh); }
                if screen == Screen::Files {
                    self.screen = Screen::Chat;
                    if self.right_pane == Some(RightPane::Files) { self.right_pane = None; return Task::none(); }
                    self.right_pane = Some(RightPane::Files);
                    return self.files.reset(self.workspace()).map(Message::Files);
                }
                if screen == Screen::Git {
                    self.screen = Screen::Chat;
                    if self.right_pane == Some(RightPane::Review) { self.right_pane = None; return Task::none(); }
                    self.right_pane = Some(RightPane::Review);
                    let _ = self.git.reset(self.workspace());
                    return self.git.update(git::GitMessage::Refresh).map(Message::Git);
                }
                if screen == Screen::Terminal {
                    self.screen = Screen::Chat;
                    self.right_pane = if self.right_pane == Some(RightPane::Terminal) { None } else { Some(RightPane::Terminal) };
                    self.sync_terminal_context();
                    if self.right_pane.is_some() { return self.terminal.ensure_shell().map(Message::Terminal); }
                    return Task::none();
                }
                self.screen = screen;
                if screen == Screen::Provider { return settings::reopen(self); }
                if screen == Screen::Pets { return pets::update(self, pets::Action::Open); }
                if screen == Screen::Workspaces { return self.project_discovery.refresh(self.projects.clone(), false).map(Message::ProjectDiscovery); }
                if screen==Screen::Tools{return capabilities::open(self);}
                if screen == Screen::Messaging { return self.messaging.load(self.library.clone()).map(Message::Messaging); }
                if screen == Screen::Cron {
                    return self.open_routines();
                }
                if matches!(screen, Screen::CommandCenter | Screen::Agents) { self.refresh_command_center(); }
                if screen == Screen::Artifacts {
                    return self.artifacts.refresh(self.library.clone(), self.current.clone().map(|summary| (summary, self.history.clone()))).map(Message::Artifacts);
                }
            }
            Message::ChoosePortal(portal) if !self.running => {
                return self.models_update(models::Action::Preset(if portal {models::Preset::Nous} else {models::Preset::OpenRouter}));
            }
            Message::BaseUrl(value) if !self.running => {
                if value != self.config.base_url {
                    self.config.api_key.clear();
                    if let Some(settings) = &mut self.config.cliproxyapi {
                        std::sync::Arc::make_mut(settings).management_api_key.clear();
                    }
                    self.models.selected_endpoint = None;
                    self.models.invalidate();
                }
                self.config.base_url = value;
                self.models.load_options(&self.config);
            }
            Message::Model(value) if !self.running => {self.config.model = value;self.models.load_options(&self.config);self.models.options.provider_group = None;},
            Message::ApiKey(value) if !self.running => {self.config.api_key = value;self.models.invalidate();},
            Message::Models(action)=>return self.models_update(action),
            Message::Voice(action)=>return self.voice_update(action),
            Message::ChoosePortal(_) | Message::BaseUrl(_) | Message::Model(_) | Message::ApiKey(_) => {},
            Message::SaveProvider => {
                return self.models_update(models::Action::ApplyProvider(true));
            }
            Message::PortalStart if !self.running && !self.portal_starting && self.portal_cancel.is_none() => {
                self.portal_starting = true; self.banner = None; self.settings_view = settings::View::Accounts;
                self.portal_id = self.portal_id.wrapping_add(1); let id = self.portal_id;
                return Task::perform(async { portal::begin_login().await.map_err(|e| format!("{e:#}")) }, move |result| Message::PortalBegun(id, result));
            }
            Message::PortalStart => {},
            Message::PortalBegun(id, result) if id == self.portal_id => {
                self.portal_starting = false;
                match result {
                    Ok(login) => {
                        if let Err(error) = open_url(&login.verification_url) { self.error(error); }
                        let cancel = CancellationToken::new(); self.portal_cancel = Some(cancel.clone()); self.portal_login = Some(login.clone());
                        return Task::perform(async move { login.finish(cancel).await.map_err(|e| format!("{e:#}")) }, move |result| Message::PortalFinished(id, result));
                    }
                    Err(error) => self.error(crate::tr_format!("Could not start Nous Portal sign in: {error}", "无法启动 Nous Portal 登录：{error}", "無法啟動 Nous Portal 登入：{error}")),
                }
            }
            Message::PortalFinished(id, result) if id == self.portal_id => {
                self.portal_connected=portal::is_available();
                let _ = free_tier::update(self, free_tier::Action::Refresh);
                self.portal_cancel = None; self.portal_login = None;
                match result {
                    Ok(()) => {
                        self.config = self.portal_config();
                        self.models.invalidate();self.models.load_options(&self.config);
                        if let Err(error) = Preferences::save(&self.config, None) { self.error(error); }
                        else {
                            self.note(tr("Signed in with Nous Portal."));
                            if std::mem::take(&mut self.return_to_composer){
                                self.screen=Screen::Chat;
                                let held=starter::release(self);
                                return Task::batch([self.discover_models(),widget::operation::focus(COMPOSER_ID),held]);
                            }
                            self.screen=Screen::Provider;self.settings_view=settings::View::Accounts;return self.discover_models();
                        }
                    }
                    Err(error) => self.error(crate::tr_format!("Nous Portal sign in: {error}", "Nous Portal 登录：{error}", "Nous Portal 登入：{error}")),
                }
            }
            Message::PortalCancel => {
                if let Some(cancel) = self.portal_cancel.take() { cancel.cancel(); }
                self.portal_id = self.portal_id.wrapping_add(1); self.portal_starting = false;
                self.portal_login = None; self.note(tr("Sign in cancelled."));
            }
            Message::PortalBegun(..) | Message::PortalFinished(..) => {},
            Message::WorkspacePath(value) => self.workspace_path = value,
            Message::AddWorkspace => return self.add_project_folder(),
            Message::SelectWorkspace(id) if !self.running && self.connections.config.mode == connections::Mode::Local => {
                if let Some(library) = &self.library {
                    match library.select_project(id.as_deref()) {
                        Ok(()) => {
                            self.project = library.selected_project().unwrap_or_default(); self.refresh_sessions();
                            if let Some(summary) = self.sessions.first().cloned() { self.open_chat(summary); } else { self.create_chat(); }
                            self.banner = None;
                        }
                        Err(error) => self.error(crate::tr_format!("Could not select workspace: {error:#}", "无法选择工作区：{error:#}", "無法選擇工作區：{error:#}")),
                    }
                }
            }
            Message::SelectWorkspace(_) => {},
            Message::RenameWorkspace(id) => {
                self.workspace_rename = self.projects.iter().find(|project| project.id == id)
                    .map(|project| (id, project.name.clone()));
            }
            Message::MoveWorkspace(id, up) => {
                if let Some(library) = &self.library {
                    match library.move_project(&id, up) {
                        Ok(projects) => self.projects = projects,
                        Err(error) => self.error(crate::tr_format!("Could not move project: {error:#}", "无法移动项目：{error:#}", "無法移動專案：{error:#}")),
                    }
                }
            }
            Message::WorkspaceName(name) => {
                if let Some((_, current)) = &mut self.workspace_rename { *current = name; }
            }
            Message::CancelWorkspaceRename => self.workspace_rename = None,
            Message::SaveWorkspaceName => {
                if let (Some(library), Some((id, name))) = (&self.library, &self.workspace_rename) {
                    match library.rename_project(id, name) {
                        Ok(_) => {
                            let root = library.root().to_owned();
                            self.projects = library.projects().unwrap_or_default();
                            self.project = library.selected_project().unwrap_or_default();
                            self.workspace_rename = None;
                            self.banner = None;
                            return self.sync_workspace_memory(root);
                        }
                        Err(error) => self.error(crate::tr_format!("Could not rename project: {error:#}", "无法重命名项目：{error:#}", "無法重新命名專案：{error:#}")),
                    }
                }
            }
            Message::WorkspaceMemorySynced(Ok(value)) if value["projects_ready"] == false => {
                self.note(tr("Project saved. Its memory file will update after the current memory query."));
            }
            Message::WorkspaceMemorySynced(Err(error)) => {
                self.error(crate::tr_format!("Project saved. Could not update project memory: {error}", "项目已保存。无法更新项目记忆：{error}", "專案已儲存。無法更新專案記憶：{error}"));
            }
            Message::WorkspaceMemorySynced(Ok(_)) => {}
            Message::ArchiveResults(scope, result) => {
                if self.archive_scope().as_ref() == Some(&scope) {
                    match result {
                        Ok(data) => {
                            let hits: Vec<_> = data["hits"].as_array().into_iter().flatten()
                                .filter_map(|hit| Some((hit["rel"].as_str()?.to_owned(), hit["text"].as_str()?.to_owned())))
                                .collect();
                            if hits.is_empty() {
                                self.archive_results = None;
                                self.note(tr("No Archive results."));
                            } else {
                                self.archive_results = Some((scope, hits));
                            }
                        }
                        Err(error) => self.error(crate::tr_format!("Archive search failed: {error}", "归档搜索失败：{error}", "搜尋封存失敗：{error}")),
                    }
                }
            }
            Message::DismissArchiveResults => self.archive_results = None,
            Message::OpenPluginPage(page) => {
                let p = ui::palette(self.dark);
                match Session::default_dir().map_err(|error| error.to_string())
                    .and_then(|data| plugin_pages::build(&data, &page, [p.background, p.foreground, p.muted, p.border]))
                {
                    Ok(file) => { self.plugin_page = Some((page.id, file)); self.screen = Screen::PluginPage; }
                    Err(error) => self.error(error),
                }
            }
            Message::Updates(action) => return updates::update(self, action),
            Message::MachineVersions(action) => return machine_versions::update(self, action),
            Message::OpenPluginLink(link) => { self.webview.clear_offer(); return self.update(Message::Link(link)); }
            Message::BrowseWorkspace => return self.browse_project_folder(false),
            Message::FolderChosen(id, chosen) => return self.project_folder_chosen(id, chosen),
            message @ (Message::Dismiss | Message::DismissRecovery) => self.dismiss(message),
            Message::RenameStart => self.rename = self.current.as_ref().map(|s| s.title.clone()),
            Message::RenameChanged(value) => self.rename = Some(value),
            Message::RenameSave => {
                if let (Some(current), Some(title)) = (&self.current, self.rename.clone()) {
                    let title = title.trim().to_owned();
                    if title.is_empty() || title.chars().count() > 200 {
                        self.error(tr("Chat titles must contain 1-200 characters."));
                    } else if current.source == SessionSource::Native {
                        match self.rename_gateway(title, self.run_id) {
                            Ok(task) => return task,
                            Err(error) => self.error(error),
                        }
                    } else if let Some(library) = &self.library {
                        match library.rename_session(&current.id, &title) {
                            Ok(updated) => { self.current = Some(updated); self.rename = None; self.refresh_sessions(); }
                            Err(error) => self.error(crate::tr_format!("Could not rename chat: {error:#}", "无法重命名聊天：{error:#}", "無法重新命名聊天：{error:#}")),
                        }
                    }
                }
            }
            Message::Copy(value) => return iced::clipboard::write(value),
            Message::Link(url) => {
                if url.starts_with("https://") || url.starts_with("http://") { if let Err(error) = open_url(&url) { self.error(error); } }
                else { self.note(tr("Only HTTP and HTTPS links can be opened from a response.")); }
            }
            Message::Scrolled(is_hud, bottom, offset) => return self.scrolled(is_hud, bottom, offset),
            Message::HistoryPage(epoch, direction) => return self.show_page(epoch, direction),
            Message::ChatAnchorMeasured(is_hud, anchor) => {
                if !self.pending_scroll_restore && !self.follow_stream && is_hud == self.hud_transcript_active() {
                    self.chat_anchor = anchor;
                }
            }
            Message::RestoreChatScroll(epoch) => return self.restore_chat_scroll(epoch),
            Message::ApplyChatScroll(epoch, is_hud, offset) => {
                if epoch != self.scroll_restore_epoch || is_hud != self.hud_transcript_active() {
                    return Task::none();
                }
                if let Some(offset) = offset {
                    self.chat_scroll = Some(offset);
                    return widget::operation::scroll_to(chat_scroll::scroll_id(is_hud), offset)
                        .chain(Self::finish_chat_scroll_restore(epoch));
                }
                self.pending_scroll_restore = false;
            }
            Message::FinishChatScrollRestore(epoch) => {
                if epoch == self.scroll_restore_epoch {
                    self.pending_scroll_restore = false;
                }
            }
            Message::Files(files::Action::OpenFolder) => { self.screen = Screen::Workspaces; return self.update(Message::BrowseWorkspace); }
            Message::Files(action) => return self.files.update(action).map(Message::Files),
            Message::Terminal(terminal::Action::AddToChat(selection)) => {
                self.composer.perform(text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(selection))));
                if let Err(error) = self.save_draft() { self.error(error); }
                return widget::operation::focus(COMPOSER_ID);
            }
            Message::OpenAgentTerminal(terminal_id) => {
                if !mercury_engine::herdr::valid_id(&terminal_id) {
                    self.error(tr("This result does not contain a valid agent terminal ID."));
                    return Task::none();
                }
                self.sync_terminal_context();
                self.screen = Screen::Terminal;
                self.right_pane = Some(RightPane::Terminal);
                return self.terminal.update(terminal::Action::AttachExisting(terminal_id)).map(Message::Terminal);
            }
            Message::Terminal(action) => return self.terminal.update(action).map(Message::Terminal),
            Message::Artifacts(action) => {
                let (task, effect) = self.artifacts.update(action, self.library.clone(), self.current.clone().map(|summary| (summary, self.history.clone())));
                #[cfg(any(test, feature = "ui-test"))]
                if std::env::var_os("MERCURY_OPEN_ARTIFACT").is_some() && self.artifacts.html_preview().is_some() { self.screen = Screen::Artifacts; }
                let effect = match effect {
                    Some(artifacts::Effect::OpenSession(id)) => {
                        if let Some(library) = &self.library {
                            match library.session(&id) {
                                Ok(summary) if !self.running => { self.open_chat(summary); Task::none() },
                                Ok(_) => { self.note(tr("Stop the current response before opening another session.")); Task::none() },
                                Err(error) => { self.error(crate::tr_format!("Could not open artifact session: {error:#}", "无法打开生成内容所在的会话：{error:#}", "無法開啟產出內容所在的工作階段：{error:#}")); Task::none() },
                            }
                        } else { Task::none() }
                    }
                    Some(artifacts::Effect::OpenLink(url)) => { self.webview.clear_offer(); self.update(Message::Link(url)) }
                    Some(artifacts::Effect::OpenFile(path)) => {
                        let opener = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
                        if let Err(error) = std::process::Command::new(opener).arg(&path).spawn() { self.error(crate::tr_format!("Could not open the file: {error}", "无法打开文件：{error}", "無法開啟檔案：{error}")); }
                        Task::none()
                    }
                    Some(artifacts::Effect::Copy(value)) => iced::clipboard::write(value),
                    Some(artifacts::Effect::Notice(text, true)) => { self.error(text); Task::none() }
                    Some(artifacts::Effect::Notice(text, false)) => { self.note(text); Task::none() }
                    None => Task::none(),
                };
                // The portal Library decodes the pictures it now shows.
                let pictures = if self.artwork.is_some() { self.artifacts.portal_sync().map(Message::Artifacts) } else { Task::none() };
                return Task::batch([task.map(Message::Artifacts), effect, pictures]);
            }
            Message::Git(git::GitMessage::Close) => self.right_pane = None,
            Message::Cron(_) | Message::OpenRoutineChat(_) if self.remote_routines() => {}
            Message::Scheduled(action) if self.remote_routines() => return self.remote_schedule(action),
            Message::Scheduled(scheduled::Action::Close) => self.screen = Screen::Chat,
            Message::OpenRoutineChat(job) => {
                let Some(root) = self.library.as_ref().map(|library| library.root().to_owned()) else { return Task::none(); };
                let connection = remote::Connection::new(root, remote::Route::Local, self.config.clone());
                return Task::perform(async move {
                    let reply = connection.request("cron.chat", serde_json::json!({"job_id":job})).await?;
                    reply["session_id"].as_str().map(str::to_owned).ok_or_else(|| tr("Routine chat unavailable").to_owned())
                }, |result| Message::Scheduled(scheduled::Action::OpenedRoutine(result)));
            }
            Message::Cron(action) => return self.cron_action(action),
            Message::Scheduled(scheduled::Action::Trigger(id)) => {
                let Some(root) = self.library.as_ref().map(|library| library.root().to_owned()) else { return Task::none(); };
                let connection = remote::Connection::new(root, remote::Route::Local, self.config.clone());
                let request_id = match self.scheduled.trigger_identity(&id) { Ok(id) => id, Err(error) => { self.error(error); return Task::none(); } };
                let task_job = id.clone(); let task_request = request_id.clone();
                return Task::perform(async move {
                    let reply = connection.request("cron.trigger", serde_json::json!({"job_id":id,"request_id":request_id})).await?;
                    scheduled::TriggerResult::from_reply(&reply)
                }, move |result| Message::Scheduled(scheduled::Action::Triggered(task_job.clone(), task_request.clone(), result)));
            }
            Message::Scheduled(scheduled::Action::Triggered(job, request, result)) => {
                match self.scheduled.acknowledge_trigger(&job, &request, result) {
                    Ok(scheduled::TriggerResult::Chat(id)) => return self.update(Message::Scheduled(scheduled::Action::OpenedRoutine(Ok(id)))),
                    Ok(scheduled::TriggerResult::Completed { .. }) => {
                        self.screen = Screen::Cron;
                        self.note(tr("Scheduled script completed. Its output is shown in the run details."));
                    }
                    Err(error) => self.error(error),
                }
                return self.scheduled.update(scheduled::Action::Refresh, self.config.clone()).map(Message::Scheduled);
            }
            Message::Scheduled(scheduled::Action::OpenedRoutine(result)) => {
                match result {
                    Ok(id) if !self.running => if let Some(library) = &self.library && let Ok(summary) = library.session(&id) { self.open_chat(summary); self.screen = Screen::Chat; },
                    Ok(_) => self.note(tr("Routine started. Open its run chat to review any approval requests.")),
                    Err(error) => self.error(error),
                }
                return self.scheduled.update(scheduled::Action::Refresh, self.config.clone()).map(Message::Scheduled);
            }
            Message::Scheduled(scheduled::Action::Remote(_)) => {}
            Message::Scheduled(scheduled::Action::OpenRunChat(id, inbox)) => self.open_local_result(&id, inbox),
            Message::Scheduled(action) => return self.local_schedule(action),
            Message::LocalGateway(action) => {
                if matches!(action, local_gateway::Action::Stop | local_gateway::Action::Restart) {
                    accounts::sign_in::gateway_down(self);
                }
                let profile = self.library.as_ref().map(|library| library.root().to_path_buf());
                return self.local_gateway.update(action, profile, self.config.clone()).map(Message::LocalGateway);
            }
            Message::Git(action) => return self.git.update(action).map(Message::Git),
            Message::Import(action) => return self.update_import(action),
            Message::ProjectDiscovery(action) => {
                let (task, selected) = self.project_discovery.update(action, self.projects.clone());
                let mut tasks = vec![task.map(Message::ProjectDiscovery)];
                if let Some(path) = selected && !self.running {
                    self.workspace_path = path.to_string_lossy().into_owned();
                    tasks.push(self.update(Message::AddWorkspace));
                }
                return Task::batch(tasks);
            }
            Message::Backup(action) => {
                let running = self.running;
                if matches!(&action, backup::Action::Export | backup::Action::Import) && !running {
                    if let Err(error) = self.save_draft() { self.error(crate::tr_format!("Could not save current chat before backup: {error}", "备份前无法保存当前聊天：{error}", "備份前無法儲存目前聊天：{error}")); return Task::none(); }
                }
                let imported = self.backup.imported(&action, self.library.as_ref());
                let task = self.backup.update(action, self.library.clone(), running).map(Message::Backup);
                if imported { self.refresh_sessions(); }
                return task;
            }
            Message::Messaging(action) => {
                let (task, effects) = self.messaging.update(action, self.library.clone(), self.library.as_ref().map(|lib| (lib.root().to_owned(), self.config.clone())));
                let mut tasks = vec![task.map(Message::Messaging)];
                for effect in effects {
                    match effect {
                        // Incoming messages are committed to the native inbox before
                        // delivery. Reading them never replaces the foreground chat.
                        messaging::Effect::Incoming(message) => { let _ = message.message_id; }
                        messaging::Effect::OpenLink(url) => tasks.push(self.update(Message::Link(url))),
                    }
                }
                return Task::batch(tasks);
            }
            Message::Close => {
                self.usage_frames.tick(!self.minimized);
                self.voice.stop_all();
                #[cfg(target_os="macos")]
                if let Some(library)=&self.library {if let Err(error)=window_bounds::save(library.root()){self.note(crate::tr_format!("Could not save window position: {error}", "无法保存窗口位置：{error}", "無法儲存視窗位置：{error}"));}}
                if let Some(library) = &self.library && let Err(error) = self.appearance.flush(library.root()) { self.error(crate::tr_format!("Could not save appearance settings: {error}", "无法保存外观设置：{error}", "無法儲存外觀設定：{error}")); return Task::none(); }
                let current = self.save_draft();
                let pending = self.draft_outbox.flush();
                if let Err(error) = current.and(pending) { self.error(crate::tr_format!("Could not save your draft: {error}", "无法保存草稿：{error}", "無法儲存草稿：{error}")); return Task::none(); }
                if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
                accounts::sign_in::gateway_down(self);
                self.messaging.shutdown();
                self.project_discovery.stop();
                if let Some(cancel) = self.portal_cancel.take() { cancel.cancel(); }
                self.finish_recovery();
                accessibility::close();
                return iced::exit();
            }
            Message::SystemTheme(mode) => {
                self.portal_dark = mode == iced::theme::Mode::Dark;
                self.apply_system_dark();
                #[cfg(feature = "ui-test")]
                if std::env::var_os("MERCURY_TEST_CAPTURE").is_some() {
                    if let Ok(preference) = std::env::var("MERCURY_TEST_THEME") {
                        match preference.as_str() { "light" => { self.dark = false; return Task::none(); }, "dark" => { self.dark = true; return Task::none(); }, _ => {} }
                    }
                }
            }
            Message::SystemThemePoll => {
                if self.appearance.preferences.mode == appearance::Mode::System { self.apply_system_dark(); }
            }
            Message::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            Message::WindowMinimized(revision, minimized) => {
                if revision == self.visibility_revision { self.minimized = minimized.unwrap_or(false); }
            }
            Message::Motion(_) => {}
            // The choice the user made, not a flip of the default: a failure arriving later must not
            // turn an opened run's toggle into a fold.
            Message::ToggleToolRun(epoch, turn, start, open) => {
                if epoch == self.run_id { self.tool_runs_open.insert((epoch, turn, start), open); }
            }
            Message::TogglePinnedSection => self.pinned_collapsed = !self.pinned_collapsed,
            Message::ToggleAgentChats(agent) => {
                let key = self.agent_fold_key(&agent);
                self.agent_chats_folded = if self.agent_chats_folded.as_ref() == Some(&key) { None } else { Some(key) };
            }
            Message::ToggleFolder(key) => {
                if !self.folded_folders.remove(&key) { self.folded_folders.insert(key); }
            }
            Message::ToggleChatSearch => return self.toggle_chat_search(),
            Message::FlipPanes => self.flipped = !self.flipped,
            Message::ToggleLayout => self.layout_menu = !self.layout_menu,
            Message::ToggleAttach => self.attach_menu = !self.attach_menu,
            Message::Reasoning(action)=>return reasoning::update(self,action),
            Message::Notification(action) => {
                if matches!(action, notifications::Action::Focus(true)) { self.usage_stats.refresh_consent(); self.usage_frames.reload(); }
                let visibility = if matches!(action, notifications::Action::Focus(_)) && let Some(main) = self.webview.window {
                    self.visibility_revision += 1;
                    let revision = self.visibility_revision;
                    iced::window::is_minimized(main).map(move |minimized| Message::WindowMinimized(revision, minimized))
                } else { Task::none() };
                return Task::batch([notifications::update(self, action), visibility]);
            }
            #[cfg(feature = "portal-billing")]
            Message::Billing(action)=>return billing::update(self,action),
            Message::Capability(action)=>return capabilities::update(self,action),
            Message::Bot(action) => {
                if self.chat.is_remote() || self.connections.config.mode != connections::Mode::Local { return bots::update_remote(self, action); }
                return bots::update(self, action);
            }
            Message::HandoffTick => {
                if let Some(uri) = self.library.as_ref().and_then(|l| handoff_ipc::receive(l.root())) {
                    if uri == handoff_ipc::LAUNCH {
                        if self.main_window_ready && let Some(main) = self.webview.window {
                            let reveal = if self.hud.on { self.update(Message::Hud(hud::Action::Toggle)) } else { Task::none() };
                            return Task::batch([reveal, iced::window::minimize(main, false), iced::window::gain_focus(main)]);
                        }
                        return Task::none();
                    }
                    self.screen = Screen::Provider; self.settings_view = settings::View::Gateways;
                    let focus = self.webview.window.map(iced::window::gain_focus).unwrap_or_else(Task::none);
                    return Task::batch([connections::update(self, connections::Action::HandoffUri(uri)), focus]);
                }
            }
            Message::Tls(action) => return tls_prompt::update(self, action),
            Message::Connection(action) => {
                let root = self.library.as_ref().map(|library| library.root());
                let Some(action) = self.connections.accept_reply(root, action) else {
                    return Task::none();
                };
                let disconnecting = matches!(&action, connections::Action::DisconnectSaved(_));
                let mut purge = Vec::new();
                if matches!(action, connections::Action::ResetUnreadableGatewaySignIns) {
                    let routes: Vec<_> = self.gateway_pool.keys().filter(|route| matches!(route, remote::Route::Remote { .. })).cloned().collect();
                    for route in routes {
                        self.discard_signed_out(&route);
                        if let (Some(library), Some(key)) = (&self.library, route.view_key()) { purge.push(remote::cache(&library.root().join("gateway-views"), &key)); }
                        if let Some(conn) = self.gateway_pool.remove(&route) { conn.close(); }
                    }
                }
                if let connections::Action::GatewaySignedIn(_, url, Ok(_)) | connections::Action::GatewaySignedOut(_, url, Ok(())) = &action {
                    let stale: Vec<_> = self.gateway_pool.keys().filter(|route| route.auth_origin() == Some(url.trim().trim_end_matches('/'))).cloned().collect();
                    for route in stale {
                        if matches!(action, connections::Action::GatewaySignedOut(..)) {
                            self.discard_signed_out(&route);
                            if let (Some(library), Some(key)) = (&self.library, route.view_key()) {
                                purge.push(remote::cache(&library.root().join("gateway-views"), &key));
                            }
                        }
                        if let Some(conn) = self.gateway_pool.remove(&route) { conn.close(); }
                    }
                }
                let switch = self.connections.switches_gateway(&action);
                let connection = connections::update(self, action);
                if switch { self.refresh_gateway_route(); teams::clear(self); }
                else if disconnecting { teams::clear(self); }
                for path in purge {
                    self.draft_outbox.retire_under(&path);
                    if let Err(error) = remote::remove_cache(&path) { self.error(crate::tr_format!("Could not remove the signed-out gateway cache: {error}", "无法清除已退出登录的网关缓存：{error}", "無法清除已登出閘道的快取：{error}")); }
                }
                return connection;
            }
            Message::Onboarding(action)=>return onboarding::update(self,action),
            Message::Tray(action) => return tray::update(self, action),
            Message::Starter(action) => return starter::update(self, action),
            Message::UsageStats(action) => return usage_stats::update(self, action),
            Message::UsageFrames(action) => return usage_frames::update(self, action),
            Message::BotScreen(action) => return bot_screen::update(self, action),
            Message::Slash(action)=>return slash::update(self,action),
            Message::Account(action) => return accounts::update(self, action),
            Message::Webhook(action) => return webhooks::update(self, action),
            Message::SubagentOpen(id) => self.subagent_open = id,
            Message::QuickEntry(action) => return quick_entry::update(self, action),
            Message::Overlay(action) => return overlays::update(self, action),
            Message::Pet(action) => return pets::update(self, action),
            Message::Profile(action) => return profiles::update(self, action),
            Message::Starmap(action) => return starmap::update(self, action),
            Message::OpenInWindow(id) => {
                if self.draft_files.pending > 0 {
                    self.note(tr("Wait for the attachment to finish before opening another window."));
                    return Task::none();
                }
                if let Err(error) = self.save_draft() {
                    self.error(crate::tr_format!("Could not save your draft: {error}", "无法保存草稿：{error}", "無法儲存草稿：{error}"));
                    return Task::none();
                }
                self.session_menu = None;
                let args = self.window_scope(&id).args(&id);
                match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(args).spawn()) {
                    Ok(_) => self.note(tr("Opened in a new window")),
                    Err(e) => self.error(crate::tr_format!("Could not open a new window: {e}", "无法打开新窗口：{e}", "無法開啟新視窗：{e}")),
                }
            }
            Message::SyncTick => sync::tick(self),
            #[cfg(feature = "ui-test")]
            Message::HudTestInput => {
                #[cfg(target_os = "macos")]
                if let Some(id) = self.hud.window {
                    let probe = Task::perform(async { tokio::time::sleep(std::time::Duration::from_millis(1500)).await; }, |_| Message::HudTestInput);
                    if self.composer.text().trim().is_empty() { return Task::batch([iced::window::run(id, |w| hud_native::synthesize(w, 300.0, 52.0, "hi")).discard(), probe]); }
                    eprintln!("HUDINPUT composer={:?}", self.composer.text());
                }
            }
            Message::Hud(action) => { let window = self.webview.window; if matches!(action, hud::Action::Toggle) && !self.hud.on { self.screen = Screen::Chat; } let busy = self.running || !self.approvals.is_empty(); return self.hud.update(window, busy, action, Message::Hud); }
            // Only the app window hosts the preview webview; the HUD band never does.
            Message::WindowId(id) => {
                let was_ready = self.main_window_ready;
                if id.is_some() && (self.webview.window.is_none() || self.webview.window == id) {
                    self.main_window_ready = true;
                }
                // Iced only applies widget operations to interfaces that already
                // exist, so the composer can take focus only once the main window is
                // open. The theme lookup delays the open, so the focus task cannot
                // ride along with the rest of the startup batch.
                let focus = if self.main_window_ready && !was_ready { widget::operation::focus(COMPOSER_ID) } else { Task::none() };
                self.notice_recovery(was_ready);
                // The first window: come forward like any launched app (Electron does), so the window
                // opens on the Space the user is looking at instead of behind a full-screen app.
                if self.webview.window.is_none() && let Some(main) = id {
                    self.webview.window = id;
                    quick_entry::activate_app();
                    return Task::batch([focus, iced::window::gain_focus(main), self.sync_webview()]);
                }
                return Task::batch([focus, self.sync_webview()]);
            }
            Message::WindowClose(id) if self.overlays.pet == Some(id) => return self.update(Message::Overlay(overlays::Action::TogglePet)),
            Message::WindowClose(id) if self.overlays.wake == Some(id) => return Task::none(),
            Message::WindowClose(id) if self.quick_entry.window == Some(id) => return self.update(Message::QuickEntry(quick_entry::Action::Dismiss)),
            Message::WindowClose(id) if self.hud.window == Some(id) => return self.update(Message::Hud(hud::Action::Toggle)),
            Message::WindowClose(_) => return self.update(Message::Close),
            Message::WebviewTick => {}
            Message::WebviewBounds(bounds) => if self.webview.measured(bounds) { return self.sync_webview(); },
            Message::PortalAccent(accent) => if let Some(library) = &self.library && let Err(e) = shell_art::choose(library.root(), shell_art::Choice { accent: Some(accent), ..Default::default() }) { self.error(format!("Could not save the color: {e}")); },
            Message::PortalBackground(background) => if let Some(library) = &self.library && let Err(e) = shell_art::choose(library.root(), shell_art::Choice { background: Some(background), ..Default::default() }) { self.error(crate::tr_format!("Could not save the background: {e}", "无法保存背景：{e}", "無法儲存背景：{e}")); },
            Message::ColorPicker(action) => return color_picker::update(self, action),
            Message::PortalArtwork(artwork) => {
                // Choosing an artwork also leaves the classic layout, which has none.
                if let Some(library) = &self.library && let Err(e) = shell_art::choose(library.root(), shell_art::Choice { artwork: Some(artwork), classic: Some(false), ..Default::default() }) { self.error(crate::tr_format!("Could not save the artwork: {e}", "无法保存插画：{e}", "無法儲存插畫：{e}")); }
                self.artwork = Some(artwork);
            }
            Message::PortalLayout { classic } => {
                let Some(root) = self.library.as_ref().map(|library| library.root().to_path_buf()) else { return Task::none() };
                if let Err(e) = shell_art::choose(&root, shell_art::Choice { classic: Some(classic), ..Default::default() }) { self.error(crate::tr_format!("Could not save the layout: {e}", "无法保存布局：{e}", "無法儲存版面配置：{e}")); }
                self.artwork = shell_art::shell_artwork(&root, &shell_art::load_choices(&root));
            }
            Message::ProfileSetting(action)=>return profiles::settings_action(self, action),
            Message::Checkpoint(action)=>return checkpoint_ui::update(self,action),
            Message::SettingsView(view) if self.hud.on => {
                // Settings pages belong in the app window, just like other full-page destinations.
                // Closing the HUD does not depend on whether a turn is busy.
                let leave = self.hud.update(self.webview.window, false, hud::Action::Toggle, Message::Hud);
                return Task::batch([leave, self.update_message(Message::SettingsView(view))]);
            }
            Message::SettingsView(view) => {
                self.prepare_navigation();
                if view==settings::View::Vault { self.profile_settings.feedback=None; self.settings_view=view; self.screen=Screen::Provider; return vault::update(self,vault::Message::Refresh); }
                if view==settings::View::Sessions && let Some(lib)=&self.library {self.profile_settings.archived(lib);}
                self.profile_settings.feedback=None; self.settings_view = view; self.screen = Screen::Provider;
                if view==settings::View::Accounts { return accounts::sign_in::refresh(self, None); }
                if view==settings::View::Safety{return checkpoint_ui::update(self,checkpoint_ui::Action::Refresh);}
                if view == settings::View::Billing { return settings::reopen(self); }
                if view==settings::View::About{return machine_versions::update(self,machine_versions::Action::Refresh);}
                if view==settings::View::Memory{return profile_settings::load_memory_providers(self);}
                if view==settings::View::Teams{return teams::update(self,teams::Action::Refresh);}
                if view==settings::View::Models && self.models.catalog.is_empty() && !self.models.loading && self.ready() {return self.update(Message::Models(models::Action::Refresh));} }
            Message::SettingsSearch(query) => self.settings_query = query,
            Message::ToggleSettingsNavigation => {
                self.shortcuts.cancel_capture();
                self.settings_navigation_open = !self.settings_navigation_open;
            }
            Message::Statusbar(statusbar::Action::Memory(None)) if self.statusbar.shows("system-resources") => {
                let memory = Task::perform(async { tokio::task::spawn_blocking(statusbar::sample_memory).await.ok().flatten() },
                    |sample| Message::Statusbar(sample.map_or(statusbar::Action::Tick, |s| statusbar::Action::Memory(Some(s)))));
                if self.statusbar.menu != Some(statusbar::Menu::Resources) { return memory; }
                let gpu = Task::perform(async { tokio::task::spawn_blocking(statusbar::sample_gpu).await.ok().flatten() }, |gpu| Message::Statusbar(statusbar::Action::Gpu(gpu)));
                return Task::batch([memory, gpu]);
            }
            Message::Statusbar(statusbar::Action::SetApproval(mode)) => {
                let _ = self.statusbar.update(statusbar::Action::SetApproval(mode), None);
                return self.change_approval(mode);
            }
            Message::Statusbar(statusbar::Action::Approval) => {
                let _ = self.statusbar.update(statusbar::Action::Approval, None);
                if self.statusbar.menu == Some(statusbar::Menu::Approval) {
                    return self.refresh_approval(false);
                }
            }
            Message::Statusbar(action) => return self.statusbar_action(action),
            Message::Appearance(action) => {
                let Some(library) = &self.library else { self.error(tr("Appearance settings need an open local library.")); return Task::none(); };
                let language = i18n::language();
                let result = self.appearance.update(action, library.root());
                self.dark = self.appearance.preferences.dark(self.system_dark);
                // Re-arm the existing listener with the new locale on the next wake tick.
                if language != i18n::language() && self.voice.wake_listening && self.voice.preferences.locale.trim().is_empty() {
                    self.voice.cancel_input();
                }
                return match result { Ok(task) => task.map(Message::Appearance), Err(error) => { self.error(crate::tr_format!("Could not save appearance settings: {error}", "无法保存外观设置：{error}", "無法儲存外觀設定：{error}")); Task::none() } };
            }
            Message::Submit(delivery) => return self.deliver_from_composer(delivery),
            Message::QueueResume => {
                let Some(current) = self.current.as_ref() else { return Task::none(); };
                let current_id = current.id.clone();
                let tasks: Vec<_> = self.chat.pending_queue.iter()
                    .filter(|entry| entry.status == "parked")
                    .map(|entry| self.change_pending(current_id.clone(), entry.id.clone(), chat_view::QueueAction::Resume))
                    .collect();
                if tasks.is_empty() {
                    self.note(tr("No parked gateway messages to resume."));
                    return Task::none();
                }
                return Task::batch(tasks);
            }
            Message::QueuePause => {
                if self.running {
                    self.note(tr("Paused. Gateway queued messages will wait until resumed."));
                    return self.update(Message::Stop);
                }
                if self.chat.pending_queue.iter().any(|entry| entry.status == "parked") {
                    self.note(tr("Gateway queue is already paused."));
                } else {
                    self.note(tr("No active gateway turn to pause."));
                }
            }
            Message::DragWindow => return iced::window::oldest().and_then(iced::window::drag),
            Message::WindowFrame(action) => return self.window_frame.update(self.webview.window, action),
            #[cfg(feature = "ui-test")]
            Message::Capture => return match self.overlays.pet.or(self.quick_entry.window).or(self.hud.window) { Some(hud) => iced::window::screenshot(hud).map(Message::Captured), None => iced::window::oldest().and_then(iced::window::screenshot).map(Message::Captured) },
            #[cfg(feature = "ui-test")]
            Message::Captured(screenshot) => {
                if let Some(path) = std::env::var_os("MERCURY_TEST_CAPTURE") {
                    let path = PathBuf::from(path);
                    if path.is_absolute() {
                        if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
                        if let Err(error) = image::save_buffer_with_format(&path, &screenshot.rgba, screenshot.size.width, screenshot.size.height, image::ColorType::Rgba8, image::ImageFormat::Png) { eprintln!("Native UI capture failed: {error}"); }
                    }
                }
                return self.update(Message::Close);
            }
        }
        Task::none()
    }
}

fn window_input_event(event: iced::Event, status: iced::event::Status, window: iced::window::Id) -> Option<Message> {
    let input = match event {
        iced::Event::Keyboard(event) => window_keys::Input::Key(event, status),
        iced::Event::Window(iced::window::Event::Focused) => window_keys::Input::Focus(true),
        iced::Event::Window(iced::window::Event::Unfocused) => window_keys::Input::Focus(false),
        other if accessibility::viewport_changed(&other, status) => window_keys::Input::Viewport,
        _ => return None,
    };
    Some(Message::WindowInput(window, input))
}

/// Ctrl+V with an image on the clipboard: an attachment, not text. The text editor owns the key,
/// so this is only a notification - when the clipboard holds no image it emits nothing and the
/// editor's own paste stands.
fn paste_image_event(event: iced::Event, _status: iced::event::Status, window: iced::window::Id) -> Option<Message> {
    let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { modifiers, key, .. }) = event else { return None };
    let paste = matches!(&key, iced::keyboard::Key::Character(text) if text.eq_ignore_ascii_case("v"));
    (paste && modifiers.command() && !modifiers.alt()).then_some(Message::PasteImageCheck(window))
}

/// Whether a listing row is hidden because it is the open draft. A draft is a local, never-sent
/// chat: hiding the row you just opened on a remote host reads as the chat vanishing from the
/// sidebar, and the row is the only way back to it.
fn hides_as_draft(fresh_draft: bool, remote: bool, current: bool) -> bool {
    fresh_draft && !remote && current
}

type MarkdownRow = Vec<Option<markdown::Content>>;

fn update_row(row: &mut MarkdownRow, old: Option<&mercury_engine::Turn>, turn: &mercury_engine::Turn) {
    row.resize_with(turn.entries.len(), || None);
    for (index, (slot, entry)) in row.iter_mut().zip(&turn.entries).enumerate() {
        let Entry::Assistant { text, .. } = entry else {
            *slot = None;
            continue;
        };
        if let Some(content) = slot.as_mut()
            && let Some(Entry::Assistant { text: previous, .. }) = old.and_then(|t| t.entries.get(index))
            && let Some(suffix) = text.strip_prefix(previous)
        {
            content.push_str(suffix);
        } else {
            *slot = Some(markdown::Content::parse(text));
        }
    }
}

impl Mercury {
    fn visible_turns(&self) -> Range<usize> {
        if self.mounted_turns.is_empty() { chat_scroll::latest(&self.history.turns) } else { self.mounted_turns.clone() }
    }

    // Reuse overlapping rows by their absolute turn, never by a page-relative
    // position. A correction can replace previously completed text.
    fn mount_turns(&mut self, range: Range<usize>, previous: Option<&History>) {
        let old_start = self.mounted_turns.start;
        let mut rows = std::mem::take(&mut self.rendered);
        self.rendered = range.clone().map(|index| {
            let mut row = index.checked_sub(old_start)
                .and_then(|i| rows.get_mut(i))
                .map(std::mem::take)
                .unwrap_or_default();
            let old = previous.unwrap_or(&self.history).turns.get(index);
            update_row(&mut row, old, &self.history.turns[index]);
            row
        }).collect();
        self.mounted_turns = range;
    }

    fn rebuild_markdown(&mut self) {
        self.rendered.clear();
        self.mount_turns(chat_scroll::latest(&self.history.turns), None);
    }

    fn accept_snapshot(&mut self, history: History) {
        let visible = self.visible_turns();
        let previous = std::mem::replace(&mut self.history, history);
        if visible.end > self.history.turns.len() {
            self.follow_stream = true;
            self.chat_anchor = None;
            self.chat_scroll = None;
        }
        let next = if self.follow_stream || visible.is_empty() {
            chat_scroll::latest(&self.history.turns)
        } else {
            visible
        };
        self.mount_turns(next, Some(&previous));
    }

    fn streaming_parts(&mut self) -> Option<(&mut mercury_engine::Turn, Option<&mut MarkdownRow>)> {
        let at_end = self.visible_turns().end == self.history.turns.len();
        let turn = self.history.turns.last_mut().filter(|t| t.status == mercury_engine::Status::Running)?;
        Some((turn, self.rendered.last_mut().filter(|_| at_end)))
    }

    fn show_page(&mut self, epoch: u64, direction: chat_scroll::Direction) -> Task<Message> {
        if epoch != self.run_id {
            return Task::none();
        }
        if matches!(direction, chat_scroll::Direction::Latest) { return self.jump_to_latest(); }
        let Some((range, turn)) = chat_scroll::adjacent(&self.history.turns, self.visible_turns(), direction) else {
            return Task::none();
        };
        self.mount_turns(range, None);
        self.follow_stream = false;
        self.chat_anchor = Some(chat_scroll::Anchor { turn, fraction: 0.0 });
        self.schedule_chat_scroll_restore()
    }

    fn jump_to_latest(&mut self) -> Task<Message> {
        self.mount_turns(chat_scroll::latest(&self.history.turns), None);
        self.follow_stream = true;
        self.chat_scroll = None;
        self.chat_anchor = None;
        self.schedule_chat_scroll_restore()
    }

    fn follow_submission(&mut self) -> Task<Message> {
        if self.follow_stream { Task::none() } else { self.jump_to_latest() }
    }

    fn scrolled(&mut self, hud: bool, bottom: bool, offset: widget::scrollable::AbsoluteOffset) -> Task<Message> {
        if self.pending_scroll_restore || hud != self.hud_transcript_active() {
            return Task::none();
        }
        let visible = self.visible_turns();
        let following = bottom && visible.end == self.history.turns.len();
        let resumed = following && !self.follow_stream;
        self.follow_stream = following;
        self.chat_scroll = Some(offset);
        if !following {
            return chat_scroll::measure_anchor(hud, visible)
                .map(move |anchor| Message::ChatAnchorMeasured(hud, anchor));
        }
        self.chat_anchor = None;
        if resumed {
            return widget::operation::snap_to_end(chat_scroll::scroll_id(hud));
        }
        Task::none()
    }
}

fn expand_path(value: &str) -> PathBuf {
    if (value == "~" || value.starts_with("~/")) && let Some(home) = std::env::var_os("HOME") {
        return Path::new(&home).join(value.trim_start_matches('~').trim_start_matches('/'));
    }
    PathBuf::from(value)
}
fn choose_folder(
    pick: impl FnOnce(&'static str, bool) -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    pick(tr("Choose a Mercury workspace"), true)
}

fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = { let mut cmd = std::process::Command::new("rundll32"); cmd.arg("url.dll,FileProtocolHandler"); cmd };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn().map(|_| ()).map_err(|e| crate::tr_format!("Could not open link: {e}", "无法打开链接：{e}", "無法開啟連結：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_picker_requests_directories_and_forwards_the_result() {
        for result in [Ok(Some(PathBuf::from("work space"))), Ok(None), Err("unavailable".to_owned())] {
            let selected = choose_folder(|title, directories| {
                assert_eq!(title, "Choose a Mercury workspace");
                assert!(directories);
                result.clone()
            });
            assert_eq!(selected, result);
        }
    }
    #[cfg(test)]
    fn isolated(run: impl FnOnce()) {
        if interaction_tests::in_isolated_profile() {
            run();
        }
    }
    #[test]
    fn the_system_theme_poll_follows_the_kde_scheme_only_in_system_mode() {
        isolated(|| {
            let config = tempfile::tempdir().unwrap();
            std::fs::write(config.path().join("kdeglobals"), "[Colors:Window]\nBackgroundNormal=0,0,0\n").unwrap();
            unsafe {
                std::env::set_var("XDG_CONFIG_HOME", config.path());
                std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");
                std::env::remove_var("KDE_FULL_SESSION");
            }
            let (mut app, _boot) = Mercury::new();
            app.appearance.preferences.mode = appearance::Mode::System;
            app.system_dark = false;
            app.dark = false;
            let _ = app.update(Message::SystemThemePoll);
            assert!(app.system_dark && app.dark, "a dark KDE scheme applies while following the system");

            std::fs::write(config.path().join("kdeglobals"), "[Colors:Window]\nBackgroundNormal=255,255,255\n").unwrap();
            let _ = app.update(Message::SystemThemePoll);
            assert!(!app.system_dark && !app.dark, "a light KDE scheme replaces the dark one");

            app.appearance.preferences.mode = appearance::Mode::Light;
            std::fs::write(config.path().join("kdeglobals"), "[Colors:Window]\nBackgroundNormal=0,0,0\n").unwrap();
            let _ = app.update(Message::SystemThemePoll);
            assert!(!app.system_dark, "a fixed preference ignores KDE's scheme");
        });
    }
    #[test]
    fn subscriptions_follow_the_system_theme_only_on_kde_in_system_mode() {
        isolated(|| {
            unsafe {
                std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");
                std::env::remove_var("KDE_FULL_SESSION");
            }
            let (mut app, _boot) = Mercury::new();
            app.appearance.preferences.mode = appearance::Mode::System;
            let system = app.subscription().units();
            app.appearance.preferences.mode = appearance::Mode::Light;
            let light = app.subscription().units();
            assert_eq!(system, light + 1, "following the system adds the KDE poll");

            unsafe { std::env::set_var("XDG_CURRENT_DESKTOP", "GNOME") };
            app.appearance.preferences.mode = appearance::Mode::System;
            let other_system = app.subscription().units();
            app.appearance.preferences.mode = appearance::Mode::Light;
            let other_light = app.subscription().units();
            assert_eq!(other_system, other_light, "only KDE needs the poll");
        });
    }
    #[test]
    fn subscriptions_start_and_stop_with_the_wake_word_and_automatic_update_checking() {
        isolated(|| {
            let (mut app, _boot) = Mercury::new();
            let units = |app: &Mercury| app.subscription().units();

            app.voice.preferences.wake_word = false;
            app.voice.wake_listening = false;
            let quiet = units(&app);
            app.voice.preferences.wake_word = true;
            assert_eq!(units(&app), quiet + 1, "the wake word adds the rearm poll");
            app.voice.wake_listening = true;
            assert_eq!(units(&app), quiet, "an armed listener does not add another poll");
            app.voice.preferences.wake_word = false;
            assert_eq!(units(&app), quiet, "turning the wake word off stops the poll");

            app.updates.at_startup = false;
            app.secondary = false;
            let quiet = units(&app);
            app.updates.at_startup = true;
            assert_eq!(units(&app), quiet + 1, "automatic checking adds the recheck timer");
            app.secondary = true;
            assert_eq!(units(&app), quiet, "a secondary window does not check for updates");
            app.updates.at_startup = false;
            app.secondary = false;
            assert_eq!(units(&app), quiet, "turning automatic checking off stops the timer");
        });
    }
    /// The child is this test again, started as `<tests> gateway <this test> --exact`: `run` then
    /// reads a gateway command whose first option is the test's name, which the gateway refuses.
    #[test]
    fn the_entry_point_hands_a_gateway_command_to_the_gateway_before_it_opens_a_window() {
        const NAME: &str = "tests::the_entry_point_hands_a_gateway_command_to_the_gateway_before_it_opens_a_window";
        if std::env::args().nth(1).as_deref() == Some("gateway") { let _ = run(); return; }
        let profile = tempfile::tempdir().unwrap();
        for (locale, prefix) in [("en", "Gateway startup failed: "), ("zh-CN", "网关启动失败："), ("zh-Hant", "閘道啟動失敗：")] {
            let child = std::process::Command::new(std::env::current_exe().unwrap()).args(["gateway", NAME, "--exact", "--nocapture"])
                .env("MERCURY_LANGUAGE", locale)
                .env("MERCURY_DATA_DIR", profile.path().join("data")).env("HERMES_HOME", profile.path().join("home")).output().unwrap();
            assert_eq!(child.status.code(), Some(1), "the gateway's refusal ends the process");
            assert!(String::from_utf8_lossy(&child.stderr).contains(&format!("{prefix}Unknown option: {NAME}")));
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn the_main_window_is_identified_as_the_packaged_desktop_entry() {
        let id = window_settings(1.0).platform_specific.application_id;
        let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux").join(format!("{id}.desktop"));
        let entry = std::fs::read_to_string(entry).expect("the package installs a desktop entry named after the window's id");
        assert!(entry.lines().any(|line| line == format!("StartupWMClass={id}")), "X11 matches the window to the entry by its class");
    }
    #[test]
    fn only_linux_opens_the_main_window_without_the_desktops_title_bar() {
        assert_eq!(window_settings(1.0).decorations, !cfg!(target_os = "linux"));
    }
    #[test]
    fn credential_messages_are_redacted() {
        let secret = "provider-secret-that-must-not-appear";
        let debug = format!("{:?}", Message::ApiKey(secret.into()));
        assert!(!debug.contains(secret)); assert!(debug.contains("redacted"));
    }
    #[test]
    fn preferences_have_no_credential_field() {
        let value = serde_json::to_value(Preferences { base_url: "https://example.test/v1".into(), model: "example".into(), kind: ProviderKind::Auto, endpoint: Some("endpoint-1".into()), ..Default::default() }).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 3); assert!(value.get("api_key").is_none());
        assert_eq!(value["endpoint"], "endpoint-1", "the endpoint is named by its id, never its key");
    }
}

#[cfg(test)]
mod project_folder_tests {
    use super::*;
    use crate::interaction_tests::isolated_ui_test;

    const UNAVAILABLE: &str = "Folders on this computer can only be added as projects while This computer is selected.";

    fn open(app: &mut Mercury, add: bool) -> u64 {
        // The task that would show the system dialog is never run here.
        let _ = app.browse_project_folder(add);
        app.project_folder.open_request().expect("a picker is open")
    }

    fn paths(app: &Mercury) -> Vec<PathBuf> {
        let saved = app.library.as_ref().unwrap().projects().unwrap();
        saved.into_iter().map(|project| project.path).collect()
    }

    #[test]
    fn a_chosen_folder_answers_only_the_picker_that_is_open() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let chosen = || Ok(Some(folder.path().to_owned()));

            let id = open(&mut app, false);
            assert_eq!(open(&mut app, true), id, "one picker at a time");
            let _ = app.update(Message::FolderChosen(id.wrapping_sub(1), chosen()));
            assert!(app.workspace_path.is_empty() && app.project_folder.open_request().is_some());
            let _ = app.update(Message::FolderChosen(id, chosen()));
            assert_eq!(app.workspace_path, folder.path().to_string_lossy());
            assert!(app.project_folder.open_request().is_none() && paths(&app).is_empty(), "Browse only fills the field");
            let _ = app.update(Message::FolderChosen(id, Ok(Some("/answered/twice".into()))));
            assert_eq!(app.workspace_path, folder.path().to_string_lossy());
            app.workspace_path.clear();

            // Cancelling or failing leaves nothing behind, and the next request opens.
            let cancelled = open(&mut app, true);
            assert_ne!(cancelled, id);
            let _ = app.update(Message::FolderChosen(cancelled, Ok(None)));
            let failed = open(&mut app, true);
            let _ = app.update(Message::FolderChosen(failed, Err("The picker closed".into())));
            assert_eq!(app.banner.take().map(|banner| (banner.text, banner.error)), Some(("The picker closed".into(), true)));
            assert!(app.workspace_path.is_empty() && paths(&app).is_empty());

            // The palette's request adds the folder as a project.
            let adding = open(&mut app, true);
            let _ = app.update(Message::FolderChosen(adding, chosen()));
            assert_eq!(paths(&app), [folder.path().canonicalize().unwrap()]);
            assert!(app.workspace_path.is_empty() && app.project_folder.open_request().is_none());

            app.running = true;
            let _ = app.browse_project_folder(true);
            assert!(app.project_folder.open_request().is_none(), "no picker during a reply");
        });
    }

    #[test]
    fn a_folder_chosen_for_another_machine_or_profile_is_dropped() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let chosen = || Ok(Some(folder.path().to_owned()));

            // The machine changes while the picker is open.
            let id = open(&mut app, true);
            app.connections.config.mode = connections::Mode::Remote;
            let _ = app.update(Message::FolderChosen(id, chosen()));
            assert!(app.project_folder.open_request().is_none() && app.workspace_path.is_empty() && app.banner.is_none());
            app.connections.config.mode = connections::Mode::Local;
            assert!(paths(&app).is_empty());

            // The profile changes while the picker is open.
            let id = open(&mut app, true);
            let library = app.library.take();
            let _ = app.update(Message::FolderChosen(id, chosen()));
            app.library = library;
            assert!(app.project_folder.open_request().is_none() && app.workspace_path.is_empty());
            assert!(paths(&app).is_empty());
        });
    }

    #[test]
    fn leaving_and_returning_to_a_machine_does_not_revive_its_picker() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            let chosen = || Ok(Some(folder.path().to_owned()));

            // A, then B, then A again: the first request was retired while B was selected.
            let first = open(&mut app, true);
            app.connections.config.mode = connections::Mode::Remote;
            let _ = app.update(Message::FocusCommands);
            assert!(app.project_folder.open_request().is_none(), "the request ends when its machine is left");
            app.connections.config.mode = connections::Mode::Local;
            let _ = app.update(Message::FocusCommands);

            // A new picker for A is the only one a reply can answer; the late first reply is dropped.
            let second = open(&mut app, false);
            assert_ne!(second, first);
            let _ = app.update(Message::FolderChosen(first, chosen()));
            assert!(app.workspace_path.is_empty() && paths(&app).is_empty(), "the late reply adds nothing");
            assert_eq!(app.project_folder.open_request(), Some(second));
            let _ = app.update(Message::FolderChosen(second, chosen()));
            assert_eq!(app.workspace_path, folder.path().to_string_lossy());
            assert!(paths(&app).is_empty(), "the second request only filled the field");

            // The same holds for a profile that was left and selected again.
            app.workspace_path.clear();
            let first = open(&mut app, true);
            let library = app.library.take();
            let _ = app.update(Message::FocusCommands);
            app.library = library;
            let _ = app.update(Message::FolderChosen(first, chosen()));
            assert!(app.workspace_path.is_empty() && paths(&app).is_empty());
        });
    }

    #[test]
    fn the_palette_refuses_a_remote_machine_without_leaving_the_chat() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.workspace_path = "typed/by/hand".into();
            let screen = app.screen;
            app.connections.config.mode = connections::Mode::Remote;

            let _ = app.palette_command(commands::Command::OpenFolder);

            assert!(app.screen == screen, "the refusal leaves the current screen");
            assert_eq!(app.workspace_path, "typed/by/hand");
            assert!(app.project_folder.open_request().is_none());
            assert_eq!(app.banner.take().map(|banner| (banner.text, banner.error)), Some((UNAVAILABLE.into(), true)));

            app.connections.config.mode = connections::Mode::Local;
            let _ = app.palette_command(commands::Command::OpenFolder);
            assert!(app.screen == Screen::Workspaces && app.project_folder.open_request().is_some());
        });
    }

    #[test]
    fn a_remote_machine_is_told_local_folders_are_unavailable() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = tempfile::tempdir().unwrap();
            for mode in [connections::Mode::Remote, connections::Mode::Cloud, connections::Mode::Ssh] {
                app.connections.config.mode = mode;
                for add in [false, true] {
                    let _ = app.browse_project_folder(add);
                    assert!(app.project_folder.open_request().is_none(), "no local picker for {mode:?}");
                    assert_eq!(app.banner.take().map(|banner| (banner.text, banner.error)), Some((UNAVAILABLE.into(), true)));
                }
                // The same folder path typed by hand never reaches this computer's library.
                app.workspace_path = folder.path().to_string_lossy().into_owned();
                let _ = app.update(Message::AddWorkspace);
                assert_eq!(app.banner.take().map(|banner| banner.text).as_deref(), Some(UNAVAILABLE));
                assert_eq!(app.workspace_path, folder.path().to_string_lossy());
                assert!(paths(&app).is_empty());
            }
            app.connections.config.mode = connections::Mode::Local;
            let _ = app.update(Message::AddWorkspace);
            assert_eq!(paths(&app), [folder.path().canonicalize().unwrap()]);
            assert!(app.banner.is_none());
        });
    }

    #[test]
    fn only_the_first_desktop_process_owns_a_recovery_record() {
        assert!(owns_recovery(true, false));
        assert!(!owns_recovery(true, true), "a secondary window is not the owner");
        assert!(!owns_recovery(false, false), "a handoff client is not the owner");
        assert!(!owns_recovery(false, true));
    }

    #[test]
    fn the_recovery_records_belong_to_the_first_desktop_process_only() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(app.recovery_root(), None, "a handoff client owns nothing");
            HANDOFF_PRIMARY.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(app.recovery_root(), Some(root.clone()));
            app.start_recovery();
            assert_eq!(app.recovery, None, "a fresh profile has no notice");
            assert!(recovery::begin(&root).is_some(), "the primary launch recorded itself");
            recovery::noticed(&root);
            app.finish_recovery();
            app.secondary = true;
            assert_eq!(app.recovery_root(), None, "a secondary window owns nothing");
            app.secondary = false;
            recovery::begin(&root);
            app.finish_recovery();
            assert_eq!(recovery::begin(&root), None, "a deliberate exit clears the running record");
            recovery::noticed(&root);
            recovery::finished(&root);
            HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }

    #[test]
    fn a_recovery_notice_is_shown_once_the_main_window_is_usable() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let _ = recovery::begin(&root);
            app.recovery = recovery::begin(&root);
            assert!(app.recovery.is_some(), "an abandoned run leaves a notice");
            let main = app.webview.window.expect("startup reserves the main window");

            app.main_window_ready = false;
            app.recovery = recovery::begin(&root);
            let _ = app.update(Message::WindowId(Some(iced::window::Id::unique())));
            assert!(app.recovery_notice.is_none(), "no notice before the window is ready");
            assert!(app.recovery.is_some(), "the notice waits for the main window");

            app.main_window_ready = false;
            app.recovery = None;
            let _ = app.update(Message::WindowId(Some(main)));
            assert!(app.recovery_notice.is_none(), "a ready window with no notice shows nothing");

            app.main_window_ready = false;
            app.recovery = recovery::begin(&root);
            let _ = app.update(Message::WindowId(Some(main)));
            let notice = app.recovery_notice.clone().expect("the usable window shows the one notice");
            assert!(notice.contains(&root.display().to_string()), "{notice}");
            assert!(!notice.contains("restored"), "no restoration claim before Restore finishes");
            assert!(!root.join("desktop-recovery.json").exists(), "the shown notice is consumed");

            let _ = app.update(Message::WindowId(Some(main)));
            assert!(app.recovery_notice.is_some(), "a later window event shows nothing new");
            let _ = app.update(Message::DismissRecovery);
            assert!(app.recovery_notice.is_none(), "the notice can be dismissed");
            recovery::finished(&root);
            assert_eq!(recovery::begin(&root), None, "a clean exit starts normally");
            recovery::finished(&root);
        });
    }

    #[test]
    fn a_settings_launch_shows_the_recovery_notice_and_keeps_a_startup_error() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let _ = recovery::begin(&root);
            app.recovery = recovery::begin(&root);
            assert!(app.recovery.is_some(), "an abandoned run leaves a notice");
            app.screen = Screen::Provider;
            app.settings_view = settings::View::Gateways;
            app.banner = Some(Banner { text: "startup failed".into(), error: true, undo: None });
            let main = app.webview.window.expect("startup reserves the main window");
            app.main_window_ready = false;
            let _ = app.update(Message::WindowId(Some(main)));
            assert_eq!(
                app.banner.as_ref().map(|banner| (banner.text.as_str(), banner.error)),
                Some(("startup failed", true)),
                "the recovery notice does not replace the startup error"
            );
            let notice = app.recovery_notice.clone().expect("the notice shows while a settings page is open");
            let texts = interaction_tests::element_texts(app.view());
            assert!(texts.iter().any(|text| text.contains(&notice)), "the settings page draws the notice");
            assert!(texts.iter().any(|text| text == "Backend unavailable" || text == "Backend ready"), "the status bar stays under the notice: {texts:?}");
            recovery::finished(&root);
        });
    }

    #[test]
    fn the_recovery_messages_keep_their_debug_names() {
        assert_eq!(format!("{:?}", Message::DismissRecovery), "Dismiss");
        assert_eq!(format!("{:?}", Message::Dismiss), "Dismiss");
    }

    #[test]
    fn dismissing_one_notice_leaves_the_other() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.banner = Some(Banner { text: "startup failed".into(), error: true, undo: None });
            app.recovery_notice = Some("recovered".into());
            let _ = app.update(Message::DismissRecovery);
            assert!(app.recovery_notice.is_none());
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("startup failed"));
            app.recovery_notice = Some("recovered".into());
            let _ = app.update(Message::Dismiss);
            assert!(app.banner.is_none());
            assert_eq!(app.recovery_notice.as_deref(), Some("recovered"));
        });
    }

    #[test]
    fn quitting_clears_the_running_record() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            HANDOFF_PRIMARY.store(true, std::sync::atomic::Ordering::Relaxed);
            recovery::begin(&root);
            let _ = app.update(Message::Close);
            assert_eq!(recovery::begin(&root), None, "quitting is a deliberate exit");
            recovery::noticed(&root);
            recovery::finished(&root);
            HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
mod sidebar_row_tests {
    use super::*;

    #[test]
    fn only_a_local_open_draft_hides_its_own_row() {
        assert!(hides_as_draft(true, false, true), "a local draft hides its own row");
        assert!(!hides_as_draft(true, true, true),
            "a remote chat exists on the host, so opening it never hides its row");
        assert!(!hides_as_draft(true, false, false), "another chat's row is never hidden");
        assert!(!hides_as_draft(false, false, true), "no draft, no hiding");
    }

    #[test]
    fn opening_a_local_chat_adds_no_row_of_its_own() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let summary = app.library.as_ref().unwrap().create_session(None, Some("Local")).unwrap();
            app.sessions.clear();
            app.open_gateway_chat(summary);
            assert!(app.sessions.is_empty(), "a local chat's row comes from the library: {:?}",
                app.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>());
        });
    }

    #[test]
    fn an_opened_chat_says_it_is_opening_instead_of_greeting() {
        crate::interaction_tests::isolated_ui_test(|| {
            use crate::interaction_tests::element_texts;
            let (mut app, _boot) = Mercury::new();
            let summary = app.library.as_ref().unwrap().create_session(None, Some("Opening")).unwrap();
            app.current = Some(summary);
            app.screen = Screen::Chat;
            app.fresh_draft = false;
            app.chat.ready = false;

            let shown = element_texts(app.view());
            assert!(shown.iter().any(|text| text == "Opening conversation…"),
                "an opened chat that has no transcript yet says so: {shown:?}");

            app.chat.ready = true;
            let shown = element_texts(app.view());
            assert!(!shown.iter().any(|text| text == "Opening conversation…"),
                "a ready chat never says it is opening: {shown:?}");

            // With no chat open there is nothing to open: the welcome screen stays.
            app.current = None;
            app.chat.ready = false;
            app.fresh_draft = false;
            let shown = element_texts(app.view());
            assert!(!shown.iter().any(|text| text == "Opening conversation…"),
                "no open chat means no opening line: {shown:?}");
        });
    }

    #[test]
    fn only_thinking_with_text_draws_a_pane() {
        crate::interaction_tests::isolated_ui_test(|| {
            use crate::interaction_tests::element_texts;
            let (mut app, _boot) = Mercury::new();
            let summary = app.library.as_ref().unwrap().create_session(None, Some("Thinking")).unwrap();
            app.open_gateway_chat(summary);
            app.chat.ready = true;
            app.history.turns.push(mercury_engine::Turn {
                attachments: vec![], message_times: vec![], prompt: "p".into(), context: String::new(),
                model: "m".into(), status: mercury_engine::Status::Complete,
                entries: vec![mercury_engine::Entry::Assistant { text: "the answer".into(), calls: vec![], continuation: None }],
            });
            app.rendered = vec![vec![None]];

            app.chat.thinking.insert((0, 0), "   \n".into());
            let shown = element_texts(app.view());
            assert!(!shown.iter().any(|text| text == "Thinking"),
                "blank reasoning draws no pane: {shown:?}");

            app.chat.thinking.insert((0, 0), "planning the answer".into());
            let shown = element_texts(app.view());
            assert!(shown.iter().any(|text| text == "Thinking"),
                "reasoning with text draws its fold: {shown:?}");
        });
    }

    #[test]
    fn a_thinking_fold_toggles_open_and_closed() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = app.update_inner(Message::ToggleThinking(0, 1));
            assert!(app.thinking_open.contains(&(0, 1)), "the first click opens the fold");
            let _ = app.update_inner(Message::ToggleThinking(0, 1));
            assert!(!app.thinking_open.contains(&(0, 1)), "the second closes it");
        });
    }

    #[test]
    fn a_stale_menu_paste_reads_no_text() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let stale = app.run_id.wrapping_add(1);
            let out = app.update_inner(Message::PastedImage(stale, app.draft_epoch, true, Ok(None)));
            assert!(iced_runtime::task::into_stream(out).is_none(),
                "a paste from another chat does not insert its text here");
        });
    }

    #[test]
    fn the_agents_menu_toggles_and_a_pick_switches_the_agent() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.connections.config.mode = connections::Mode::Cloud;
            app.connections.stock_profiles = vec![
                crate::remote::StockProfile { name: "worker".into(), model: None },
                crate::remote::StockProfile { name: "other".into(), model: None },
            ];

            let _ = app.update_inner(Message::ToggleAgentsMenu);
            assert!(app.agents_menu, "the control opens the menu");
            let _ = app.update_inner(Message::ToggleAgentsMenu);
            assert!(!app.agents_menu, "and closes it again");

            let _ = app.update_inner(Message::PickAgent("worker".into()));
            assert_eq!(app.connections.stock_profile(), "worker", "a pick switches the agent");
            assert!(!app.agents_menu, "and closes the menu");

            app.draft_files.pending = 1;
            let epoch = app.run_id;
            let _ = app.update_inner(Message::PickAgent("other".into()));
            assert_eq!(app.connections.stock_profile(), "worker");
            assert_eq!(app.run_id, epoch);
            assert_eq!(app.draft_files.pending, 1);
            app.draft_files.pending = 0;

            // Picking the agent that is already selected changes nothing.
            let _ = app.update_inner(Message::PickAgent("worker".into()));
            assert_eq!(app.connections.stock_profile(), "worker", "a second pick keeps the selection");
        });
    }

    #[test]
    fn a_fresh_local_draft_hides_only_its_own_row() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let draft = app.library.as_ref().unwrap().create_session(None, Some("Draft")).unwrap();
            let other = app.library.as_ref().unwrap().create_session(None, Some("Other")).unwrap();
            app.current = Some(draft.clone());
            app.fresh_draft = true;
            assert!(!app.visible_session(&draft), "the open draft's own row is hidden");
            assert!(app.visible_session(&other), "another chat's row is never hidden");
            app.fresh_draft = false;
            assert!(app.visible_session(&draft), "a chat that is not a draft keeps its row");
        });
    }

    #[test]
    fn a_paste_aimed_at_another_input_does_not_read_the_clipboard() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let summary = app.library.as_ref().unwrap().create_session(None, Some("Paste")).unwrap();
            app.open_gateway_chat(summary);
            app.screen = Screen::Chat;
            let main = iced::window::Id::unique();
            app.webview.window = Some(main);
            app.composer_menu = true;

            let other = app.update_inner(Message::PasteImageCheck(iced::window::Id::unique()));
            assert!(iced_runtime::task::into_stream(other).is_none(), "a second window keeps its own paste");

            app.screen = Screen::Provider;
            let out = app.update_inner(Message::PasteImageCheck(main));
            assert!(iced_runtime::task::into_stream(out).is_none(), "a different screen keeps its paste even with a chat open");
            app.screen = Screen::Chat;

            let current = app.current.take();
            let out = app.update_inner(Message::PasteImageCheck(main));
            assert!(iced_runtime::task::into_stream(out).is_none(), "an empty chat screen stays idle");
            app.current = current;

            app.chat_search = true;
            let out = app.update_inner(Message::PasteImageCheck(main));
            assert!(iced_runtime::task::into_stream(out).is_none(), "the sidebar's search keeps the paste");
            assert!(app.composer_menu, "and leaves the composer's menu alone");

            app.chat_search = false;
            app.rename = Some("Renaming".into());
            let out = app.update_inner(Message::PasteImageCheck(main));
            assert!(iced_runtime::task::into_stream(out).is_none(), "a rename keeps the paste");

            app.rename = None;
            let out = app.update_inner(Message::PasteImageCheck(main));
            assert!(iced_runtime::task::into_stream(out).is_some(), "the composer's paste reads the clipboard");
            assert!(!app.composer_menu, "the composer's own menu closes for it");
        });
    }

    #[test]
    fn a_menu_paste_falls_back_to_the_clipboard_text_only_for_the_menu() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let epoch = app.run_id;

            // The menu's Paste asks for the text when the clipboard holds no image ...
            let out = app.update_inner(Message::PastedImage(epoch, app.draft_epoch, true, Ok(None)));
            assert!(iced_runtime::task::into_stream(out).is_some(), "the menu's paste reads the clipboard text");

            // ... the composer's Ctrl+V does not: there is nothing to insert, so nothing is read.
            let out = app.update_inner(Message::PastedImage(epoch, app.draft_epoch, false, Ok(None)));
            assert!(iced_runtime::task::into_stream(out).is_none(), "a composer paste with no image does nothing");
        });
    }

    #[test]
    fn a_current_paste_keeps_its_copy_for_the_capture() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let summary = app.library.as_ref().unwrap().create_session(None, Some("Paste")).unwrap();
            app.open_gateway_chat(summary);
            app.screen = Screen::Chat;
            app.chat.ready = true;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            std::fs::write(&path, b"png").unwrap();

            let epoch = app.run_id;
            let _ = app.update_inner(Message::PastedImage(epoch, app.draft_epoch, true, Ok(Some(path.clone()))));
            assert!(path.exists(), "the capture still has its file");
            assert_eq!(app.draft_files.pending, 1, "and the capture is counted");
        });
    }

    #[test]
    fn a_paste_that_missed_its_chat_removes_its_copy() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let library = app.library.as_ref().unwrap();
            let old = library.create_session(None, Some("Old draft")).unwrap();
            let new = library.create_session(None, Some("New draft")).unwrap();
            let new_id = new.id.clone();
            app.open_gateway_chat(old);
            let stale = app.run_id;
            app.open_gateway_chat(new);
            assert_ne!(stale, app.run_id);
            assert_eq!(app.current.as_ref().unwrap().id, new_id);
            app.chat.ready = true;

            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            std::fs::write(&path, b"png").unwrap();
            let out = app.update_inner(Message::PastedImage(stale, app.draft_epoch, true, Ok(Some(path.clone()))));
            assert!(iced_runtime::task::into_stream(out).is_none(), "the new draft starts no capture");
            assert_eq!(app.draft_files.pending, 0);
            assert!(!path.exists(), "the copy leaves with the chat it was pasted into");
            app.current = None;
            std::fs::write(&path, b"png").unwrap();
            let _ = app.update_inner(Message::PastedImage(app.run_id, app.draft_epoch, true, Ok(Some(path.clone()))));
            assert!(!path.exists(), "a paste without a chat also releases its copy");
        });
    }

    #[test]
    fn ctrl_v_with_an_image_asks_for_the_clipboard_and_other_keys_do_not() {
        let press = |key: iced::keyboard::Key, modifiers: iced::keyboard::Modifiers| {
            iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key: key.clone(), modified_key: key, physical_key: iced::keyboard::key::Physical::Unidentified(iced::keyboard::key::NativeCode::Unidentified),
                location: iced::keyboard::Location::Standard, modifiers, text: None, repeat: false,
            })
        };
        let command = iced::keyboard::Modifiers::COMMAND;
        let source = iced::window::Id::unique();
        assert!(matches!(
            paste_image_event(press(iced::keyboard::Key::Character("v".into()), command), iced::event::Status::Ignored, source),
            Some(Message::PasteImageCheck(window)) if window == source
        ));
        assert!(paste_image_event(press(iced::keyboard::Key::Character("c".into()), command), iced::event::Status::Ignored, iced::window::Id::unique()).is_none(), "copy is not a paste");
        assert!(paste_image_event(press(iced::keyboard::Key::Character("v".into()), iced::keyboard::Modifiers::SHIFT), iced::event::Status::Ignored, iced::window::Id::unique()).is_none(), "a bare v is typing");
        assert!(paste_image_event(press(iced::keyboard::Key::Character("v".into()), command | iced::keyboard::Modifiers::ALT), iced::event::Status::Ignored, iced::window::Id::unique()).is_none(), "AltGr-less alt+v is not a paste");
    }
}
