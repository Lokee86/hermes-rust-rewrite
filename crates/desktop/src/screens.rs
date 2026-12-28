//! Opt-in headless screen captures for visual parity review.
//! Run: MERCURY_DATA_DIR=<empty dir> HERMES_HOME=<empty dir> MERCURY_SHOTS=<out dir>
//!      cargo test -p mercury-desktop screens:: -- --ignored --nocapture
use super::*;
use iced_core::renderer::Headless;

async fn shoot(app: &Mercury, renderer: &mut iced::Renderer, name: &str) { shoot_element(app.view(), app, renderer, name).await }
async fn shoot_element(element: Element<'_, Message>, app: &Mercury, renderer: &mut iced::Renderer, name: &str) {
    shoot_at_width(element, app, renderer, name, 1220).await;
}

async fn shoot_at_width(
    element: Element<'_, Message>,
    app: &Mercury,
    renderer: &mut iced::Renderer,
    name: &str,
    width: u32,
) {
    let out = PathBuf::from(std::env::var_os("MERCURY_SHOTS").expect("Set MERCURY_SHOTS"));
    let size = iced::Size::new(width as f32, 800.0);
    let theme = ui::theme_for(app.dark);
    let cache = iced_runtime::user_interface::Cache::new();
    let mut tree = iced_runtime::UserInterface::build(element, size, cache, renderer);
    // Widgets settle their status (a button's Active vs Disabled) on the first redraw request, as
    // the windowed runtime sends before its first frame; without it every button draws disabled.
    let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(std::time::Instant::now()));
    let mut ignored = Vec::new();
    let _ = tree.update(&[redraw], iced::mouse::Cursor::Unavailable, renderer, &mut iced_core::clipboard::Null, &mut ignored);
    tree.draw(renderer, &theme, &iced_core::renderer::Style { text_color: theme.palette().text }, iced::mouse::Cursor::Unavailable);
    let pixels = Headless::screenshot(renderer, iced::Size::new(width, 800), 1.0, iced::Color::WHITE);
    image::save_buffer(out.join(format!("{name}.png")), &pixels, width, 800, image::ColorType::Rgba8).unwrap();
}

#[tokio::test]
#[ignore = "writes PNG captures of the main screens"]
async fn capture_screens() {
    {
        let mut fonts = iced::advanced::graphics::text::font_system().write().unwrap();
        for bytes in [include_bytes!("../assets/fonts/codicon.ttf").as_slice(), welcome::FONT_BYTES, appearance::MONO_FONT_BYTES, appearance::UI_FONT_FILES[0], appearance::UI_FONT_FILES[1], appearance::UI_FONT_FILES[2], appearance::UI_FONT_FILES[3]] {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    }
    let (mut app, _) = Mercury::new();
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None).await.unwrap();
    assert!(app.onboarding.open, "a new library opens the welcome splash");
    shoot(&app, &mut renderer, "00-welcome").await;
    let _ = app.update(Message::Onboarding(onboarding::Action::Next));
    shoot(&app, &mut renderer, "00-welcome-style").await;
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    assert!(!onboarding::State::load(app.library.as_ref().unwrap().root(), false).open, "finishing the splash is remembered");
    shoot(&app, &mut renderer, "01-chat").await;
    if let Some(library) = app.library.clone() {
        for prompt in ["hi", "second chat", "third chat"] {
            let session = library.create_session(None, None).unwrap();
            let mut history = History::default();
            history.turns.push(mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: prompt.into(), model: "m".into(), entries: vec![], status: mercury_engine::Status::Complete });
            mercury_engine::restore_conversation(&session.directory, serde_json::to_value(&history).unwrap()).unwrap();
            library.touch_session(&session.id).unwrap();
        }
        let first = library.sessions(None).unwrap().into_iter().find(|s| s.title == "hi").unwrap();
        library.rename_session(&first.id, "hi renamed").unwrap();
    }
    let _ = app.update(Message::NewChat);
    let _ = app.update(Message::NewChat);
    app.refresh_sessions();
    shoot(&app, &mut renderer, "02-sidebar").await;
    let _ = app.update(Message::Navigate(Screen::Tools));
    let count = mercury_engine::skill_catalog::entries().len();
    let _ = app.update(Message::Capability(capabilities::Action::Loaded(Ok(count))));
    shoot(&app, &mut renderer, "03-capabilities").await;
    let notes = "NousResearch/hermes-agent/skills/apple/apple-notes".to_owned();
    let _ = app.update(Message::Capability(capabilities::Action::Enable(notes.clone(), false)));
    let root = app.library.as_ref().unwrap().root().to_owned();
    assert!(mercury_engine::skill_catalog::status(&root).unwrap().disabled.contains(&notes), "switching a skill off is saved for the agent");
    let _ = app.update(Message::Capability(capabilities::Action::Search("apple".into())));
    shoot(&app, &mut renderer, "03b-capabilities-search").await;
    let _ = app.update(Message::Capability(capabilities::Action::Open(notes.clone())));
    shoot(&app, &mut renderer, "03c-capabilities-detail").await;
    let _ = app.update(Message::Capability(capabilities::Action::Show(capabilities::Page::Plugins)));
    shoot(&app, &mut renderer, "03d-capabilities-plugins").await;
    let _ = app.update(Message::Capability(capabilities::Action::Show(capabilities::Page::Toolsets)));
    let _ = app.update(Message::Capability(capabilities::Action::Toolset("file_tools", false)));
    assert!(!mercury_engine::settings::ProfileSettings::load(&root).unwrap().file_tools, "toolset switch is saved");
    shoot(&app, &mut renderer, "03e-capabilities-tools").await;
    let _ = app.update(Message::Capability(capabilities::Action::Toolset("file_tools", true)));
    let _ = app.update(Message::Capability(capabilities::Action::Show(capabilities::Page::Connectors)));
    shoot(&app, &mut renderer, "03f-capabilities-connectors").await;
    let _ = app.update(Message::Navigate(Screen::Provider));
    shoot(&app, &mut renderer, "04-settings").await;
    shoot_at_width(app.view(), &app, &mut renderer, "04-settings-compact", 600).await;
    let _ = app.update(Message::Navigate(Screen::Chat));
    // Reasoning picker: a catalog model with an effort control shows the pill;
    // a pick is saved and survives a restart.
    let reasoning_model = mercury_engine::models::Model { id: app.config.model.clone(), name: "Reasoner".into(),
        supported_parameters: vec!["reasoning".into()], free: true, ..Default::default() };
    app.models.catalog = vec![reasoning_model.clone()];
    shoot(&app, &mut renderer, "05-reasoning-pill").await;
    let pill = iced::Rectangle::new(iced::Point::new(1050.0, 738.0), iced::Size::new(60.0, 24.0));
    let _ = app.update(Message::Reasoning(reasoning::Action::Anchor(reasoning::key(&app), Some(pill))));
    assert!(app.reasoning.anchor.is_some(), "the picker opens on its trigger");
    let _ = app.update(Message::Reasoning(reasoning::Action::Pick("high")));
    assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(app.models.reasoning_label(app.config.kind), i18n::language().select("High", "高", "高"));
    shoot(&app, &mut renderer, "06-reasoning-open").await;
    let _ = app.update(Message::Reasoning(reasoning::Action::Close));
    drop(app);
    let (mut app, _) = Mercury::new();
    app.models.catalog = vec![reasoning_model];
    assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("high"), "effort survives restart");
    shoot(&app, &mut renderer, "07-reasoning-restart").await;

    // No gateway tasks run in this fixture. Restored chats must leave profile policy alone.
    for id in ["cache-hit-rate", "tokens-per-second", "system-resources", "context-usage"] {
        let _ = app.update(Message::Statusbar(statusbar::Action::ToggleItem(id)));
    }
    let _ = app.update(Message::Statusbar(statusbar::Action::Memory(Some(statusbar::sample_memory().unwrap_or((12 << 30, 16 << 30))))));
    let _ = app.update(Message::Statusbar(statusbar::Action::Approval));
    shoot(&app, &mut renderer, "08-statusbar-approval").await;
    let _ = app.update(Message::Statusbar(statusbar::Action::Context));
    shoot(&app, &mut renderer, "08b-statusbar-context").await;
    let _ = app.update(Message::Statusbar(statusbar::Action::Resources));
    let _ = app.update(Message::Statusbar(statusbar::Action::Gpu(statusbar::sample_gpu())));
    shoot(&app, &mut renderer, "08c-statusbar-resources").await;
    let _ = app.update(Message::Statusbar(statusbar::Action::Close));
    let root = app.library.as_ref().unwrap().root().to_owned();
    let saved_mode = || mercury_engine::settings::ProfileSettings::load(&root).unwrap().approval_mode;
    let original = saved_mode();
    assert_eq!(original, "smart", "both attempted changes must differ from the initial mode");
    let unavailable = tr("Approval mode unavailable. Reconnect or reopen this chat.");
    assert_eq!(app.approval_unavailable(), Some(unavailable));
    let _ = app.update(Message::Statusbar(statusbar::Action::SetApproval("off")));
    assert_eq!(saved_mode(), original);
    assert_eq!(app.profile_settings.saved.approval_mode, original);
    assert_eq!(app.approval_mode(), "unknown");
    assert!(app.banner.as_ref().is_some_and(|b| b.error && b.text == unavailable));
    shoot(&app, &mut renderer, "08d-statusbar-offline").await;
    let _ = app.update(Message::Dismiss);
    let _ = app.update(Message::Statusbar(statusbar::Action::Customize));
    shoot(&app, &mut renderer, "09-statusbar-customize").await;
    let _ = app.update(Message::Statusbar(statusbar::Action::Close));

    // Bots: create one, open its canonical chat, and come back to the roster.
    let _ = app.update(Message::Bot(bots::Action::Roster(true)));
    shoot(&app, &mut renderer, "10-bots-empty").await;
    let _ = app.update(Message::Bot(bots::Action::New));
    let _ = app.update(Message::Bot(bots::Action::Name("Research Helper".into())));
    let _ = app.update(Message::Bot(bots::Action::Description("Finds and summarizes papers".into())));
    shoot(&app, &mut renderer, "11-bots-new").await;
    let _ = app.update(Message::Bot(bots::Action::Save));
    assert_eq!(app.current.as_ref().and_then(|c| c.bot.as_deref()), Some("research-helper"), "creating a bot opens its chat");
    shoot(&app, &mut renderer, "12-bots-chat").await;
    let chat = app.current.as_ref().unwrap().id.clone();
    let _ = app.update(Message::Bot(bots::Action::Roster(false)));
    assert!(app.sessions.iter().all(|s| s.bot.is_none()), "bot chats stay out of Sessions");
    let _ = app.update(Message::Bot(bots::Action::Roster(true)));
    let _ = app.update(Message::Bot(bots::Action::Open("research-helper".into())));
    assert_eq!(app.current.as_ref().unwrap().id, chat, "a bot row always opens the same chat");
    app.screen = Screen::Bots;
    shoot(&app, &mut renderer, "13-bots-roster").await;
    // Roster sections: create one, file the bot into it, reload.
    app.screen = Screen::Chat;
    let _ = app.update(Message::Bot(bots::Action::NewSection(Some("research-helper".into()))));
    let _ = app.update(Message::Bot(bots::Action::SectionName("Clients".into())));
    let _ = app.update(Message::Bot(bots::Action::SaveSection));
    let prefs = std::fs::read_to_string(app.library.as_ref().unwrap().root().join("bots-preferences.json")).unwrap();
    assert!(prefs.contains("Clients") && prefs.contains("research-helper"), "sections persist with their bots");
    let _ = app.update(Message::Bot(bots::Action::RowMenu("research-helper".into())));
    shoot(&app, &mut renderer, "13b-bots-sections").await;
    let _ = app.update(Message::Bot(bots::Action::RowMenu("research-helper".into())));
    // Slash commands: the popup lists and filters; commands run on send.
    let _ = app.update(Message::Bot(bots::Action::Roster(false)));
    app.composer = text_editor::Content::with_text("/");
    assert!(slash::items(&app).len() > 15, "typing / lists the commands");
    shoot(&app, &mut renderer, "15-slash-popup").await;
    app.composer = text_editor::Content::with_text("/appr");
    assert_eq!(slash::items(&app).first().map(|i| i.name.as_str()), Some("/approvals"));
    app.composer = text_editor::Content::with_text("/approvals manual");
    let _ = app.update(Message::Send);
    assert_eq!(saved_mode(), original);
    assert_eq!(app.profile_settings.saved.approval_mode, original);
    assert_eq!(app.approval_mode(), "unknown");
    assert!(app.banner.as_ref().is_some_and(|b| b.error && b.text == unavailable));
    let _ = app.update(Message::Dismiss);
    assert!(app.composer.text().trim().is_empty(), "a command clears the composer");
    app.composer = text_editor::Content::with_text("/nonsense");
    let _ = app.update(Message::Send);
    assert!(app.banner.as_ref().is_some_and(|b| b.error), "unknown commands explain themselves");
    let _ = app.update(Message::SettingsView(settings::View::About));
    shoot(&app, &mut renderer, "14-about").await;

    // The redesign's dark portal shell over two of its artworks.
    let _ = app.update(Message::Navigate(Screen::Chat));
    let _ = app.update(Message::Bot(bots::Action::Roster(false)));
    app.dark = true;
    for artwork in [shell_art::Artwork::Ascend, shell_art::Artwork::Angel, shell_art::Artwork::Wing] {
        app.artwork = Some(artwork);
        shoot(&app, &mut renderer, &format!("20-dark-{}", artwork.id())).await;
    }
    let _ = app.update(Message::NewChat);
    shoot(&app, &mut renderer, "21-dark-new").await;
    let _ = app.update(Message::PortalAccent(shell_art::Accent::Green));
    let _ = app.update(Message::SettingsView(settings::View::Appearance));
    shoot(&app, &mut renderer, "21b-dark-make-it-yours-green").await;
    let _ = app.update(Message::PortalAccent(shell_art::Accent::Blue));
    for (view, name) in [(settings::View::Models, "model"), (settings::View::Chat, "chat"), (settings::View::Appearance, "appearance"), (settings::View::About, "about"),
        (settings::View::Workspace, "workspace"), (settings::View::Safety, "safety"), (settings::View::Memory, "memory"), (settings::View::Voice, "voice"),
        (settings::View::Advanced, "advanced"), (settings::View::Vault, "vault"), (settings::View::Notifications, "notifications"), (settings::View::Billing, "billing"),
        (settings::View::Accounts, "accounts"), (settings::View::ApiKeys, "apikeys"), (settings::View::CustomEndpoints, "endpoints"), (settings::View::Gateways, "gateways"),
        (settings::View::Shortcuts, "shortcuts"), (settings::View::Sessions, "sessions"), (settings::View::Backup, "backup")] {
        let _ = app.update(Message::SettingsView(view));
        shoot(&app, &mut renderer, &format!("22-dark-settings-{name}")).await;
    }
    // The connection modes are shown on the Gateways page.
    let _ = app.update(Message::SettingsView(settings::View::Gateways));
    let _ = app.update(Message::Connection(connections::Action::Mode(connections::Mode::Ssh)));
    shoot(&app, &mut renderer, "22-dark-settings-gateways-ssh").await;
    let _ = app.update(Message::Connection(connections::Action::Mode(connections::Mode::Remote)));
    shoot(&app, &mut renderer, "22-dark-settings-gateways-remote").await;
    app.dark = false;
    let _ = app.update(Message::SettingsView(settings::View::Safety));
    shoot(&app, &mut renderer, "23-light-settings-safety").await;
    let _ = app.update(Message::Navigate(Screen::Chat));
    shoot(&app, &mut renderer, "24-light-chat").await;
    app.dark = true;
    for (screen, name) in [(Screen::Tools, "capabilities"), (Screen::Artifacts, "artifacts"), (Screen::Messaging, "messaging")] {
        let _ = app.update(Message::Navigate(screen));
        shoot(&app, &mut renderer, &format!("25-dark-{name}")).await;
    }
    // An open conversation in the portal shell, then the other rail destinations.
    let _ = app.update(Message::Connection(connections::Action::Mode(connections::Mode::Local)));
    let _ = app.update(Message::Navigate(Screen::Chat));
    if let Some(id) = app.sessions.iter().find(|s| s.title == "third chat").map(|s| s.id.clone()) { let _ = app.update(Message::SelectChat(id)); }
    app.history.turns = vec![mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "Plan a three-day trip to Kyoto in spring".into(), model: "m".into(),
        entries: vec![mercury_engine::Entry::Assistant { continuation: None, calls: vec![], text: "Here's a relaxed plan.\n\n**Day 1 — Higashiyama.** Kiyomizu-dera at opening, then the lanes down to Yasaka Shrine. Evening walk along the Shirakawa canal.\n\n**Day 2 — Arashiyama.** The bamboo grove early, Tenryū-ji's garden, and a boat on the Hozu river.\n\n**Day 3 — North.** Kinkaku-ji, then the Philosopher's Path while the cherries are out.".into() }],
        status: mercury_engine::Status::Complete }];
    app.rebuild_markdown();
    shoot(&app, &mut renderer, "26-dark-conversation").await;
    // A pinned chat in its own section, and a turn whose tool calls fold into one line.
    if let Some(chat) = app.sessions.iter_mut().find(|s| s.title == "second chat") { chat.pinned = true; }
    let tool = |name: &str, result: &str| mercury_engine::Entry::Tool { id: name.into(), name: name.into(), approved: true, result: result.into(), content: None };
    app.history.turns = vec![mercury_engine::Turn { context: String::new(), attachments: vec![], message_times: vec![], prompt: "What time is it, and what's in my notes?".into(), model: "m".into(),
        entries: vec![tool("get_current_time", r#"{"local":"2026-12-09T07:58:00-07:00"}"#), tool("list_directory", "notes/"), tool("read_file", "Kyoto: book the Hozu boat."),
            mercury_engine::Entry::Assistant { continuation: None, calls: vec![], text: "It's 7:58 AM. Your notes have one open item: **book the Hozu river boat** for Kyoto.".into() }],
        status: mercury_engine::Status::Complete }];
    app.rebuild_markdown();
    shoot(&app, &mut renderer, "26c-dark-tool-run").await;
    let _ = app.update(Message::ToggleToolRun(app.run_id, 0, 0, true));
    shoot(&app, &mut renderer, "26d-dark-tool-run-open").await;
    let _ = app.update(Message::ToggleToolRun(app.run_id, 0, 0, false));
    if let Some(chat) = app.sessions.iter_mut().find(|s| s.title == "second chat") { chat.pinned = false; }
    let before = app.free_tier.status.clone();
    app.free_tier.status = before.clone().map(|status| mercury_engine::free_tier::Status { has_guest: true, available: true, ..status });
    shoot(&app, &mut renderer, "26b-dark-free-tier-rail").await;
    app.free_tier.status = before;
    for (screen, name) in [(Screen::Profiles, "agents"), (Screen::Cron, "routines"), (Screen::Starmap, "starmap"), (Screen::Files, "files-pane")] {
        let _ = app.update(Message::Navigate(screen));
        shoot(&app, &mut renderer, &format!("27-dark-{name}")).await;
    }
    let _ = app.update(Message::Navigate(Screen::Profiles));
    let _ = app.update(Message::Profile(profiles::Action::Select(profiles::current_name())));
    for (section, name) in [(profiles::Section::General, "general"), (profiles::Section::Model, "model"), (profiles::Section::Safety, "safety"), (profiles::Section::Skills, "skills")] {
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(section))));
        shoot(&app, &mut renderer, &format!("27j-dark-agent-settings-{name}")).await;
    }
    let _ = app.update(Message::Profile(profiles::Action::Settings(None)));
    let job = |id: &str, name: &str, display: &str, enabled: bool, state: &str, last: Option<&str>| -> mercury_engine::cron::Job {
        serde_json::from_value(serde_json::json!({ "id": id, "name": name, "prompt": name, "enabled": enabled, "state": state, "last_status": last,
            "schedule": { "kind": "cron", "expr": "0 8 * * *", "display": display }, "next_run_at": "2099-01-01T08:00:00Z" })).unwrap()
    };
    let _ = app.update(Message::Navigate(Screen::Cron));
    app.scheduled.show_jobs(vec![
        job("a", "Morning news digest", "Every day at 08:00", true, "scheduled", Some("ok")),
        job("b", "Weekly repo triage", "Mondays at 09:30", true, "scheduled", None),
        job("c", "Inbox zero sweep", "Every day at 17:00", true, "scheduled", Some("error")),
        job("d", "Garden watering reminder", "Every 2 days", false, "paused", None),
    ]);
    shoot(&app, &mut renderer, "27b-dark-routines-list").await;
    let _ = app.scheduled.update(scheduled::Action::Select("a".into()), app.config.clone());
    shoot(&app, &mut renderer, "27c-dark-routine-detail").await;
    seed_library(&app);
    app.artifacts.load_now(app.library.as_ref().unwrap());
    let _ = app.update(Message::Navigate(Screen::Artifacts));
    app.artifacts.portal_settle();
    shoot(&app, &mut renderer, "27d-dark-library-items").await;
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    let _ = app.update(Message::Tray(tray::Action::Toggle));
    shoot(&app, &mut renderer, "27i-dark-notifications-tray").await;
    let _ = app.update(Message::Tray(tray::Action::Close));
    let library = |app: &mut Mercury, message: artifacts::PortalMsg| { let _ = app.update(Message::Artifacts(artifacts::Message::Portal(message))); app.artifacts.portal_settle(); };
    library(&mut app, artifacts::PortalMsg::Tab(artifacts::Filter::Images));
    shoot(&app, &mut renderer, "27e-dark-library-images").await;
    let first = app.artifacts.first_image().unwrap();
    library(&mut app, artifacts::PortalMsg::View(first));
    shoot(&app, &mut renderer, "27f-dark-library-preview").await;
    library(&mut app, artifacts::PortalMsg::Enlarge);
    shoot(&app, &mut renderer, "27g-dark-library-full-window").await;
    library(&mut app, artifacts::PortalMsg::Tab(artifacts::Filter::Links));
    shoot(&app, &mut renderer, "27h-dark-library-links").await;
    library(&mut app, artifacts::PortalMsg::Tab(artifacts::Filter::All));
    app.dark = false;
    shoot(&app, &mut renderer, "28-light-routine-detail").await;
    for (screen, name) in [(Screen::Profiles, "agents"), (Screen::Messaging, "messaging"), (Screen::Artifacts, "library"), (Screen::Tools, "capabilities")] {
        let _ = app.update(Message::Navigate(screen));
        shoot(&app, &mut renderer, &format!("28-light-{name}")).await;
    }
    app.dark = true;
}

/// A chat whose replies left images, files and links behind, so Library has something to show.
pub(super) fn seed_library(app: &Mercury) {
    let library = app.library.as_ref().unwrap();
    let out = library.root().join("seeded-output");
    std::fs::create_dir_all(&out).unwrap();
    let mut reply = String::from("Here's what I made:\n\n");
    for (name, from, to) in [("kyoto-map", [74u8, 98, 160], [228u8, 140, 96]), ("bamboo-grove", [40, 110, 72], [190, 220, 120]), ("canal-at-dusk", [24, 30, 80], [242, 121, 0]), ("tea-house", [120, 60, 40], [240, 210, 170])] {
        let image = ::image::RgbImage::from_fn(320, 200, |x, y| {
            let t = (x + y) as f32 / 520.0;
            ::image::Rgb(std::array::from_fn(|c| (from[c] as f32 + (to[c] as f32 - from[c] as f32) * t) as u8))
        });
        let path = out.join(format!("{name}.png"));
        image.save(&path).unwrap();
        reply.push_str(&format!("![{name}]({})\n", path.display()));
    }
    for (name, body) in [("itinerary.md", "# Kyoto\n"), ("budget.csv", "day,yen\n1,12000\n"), ("packing-list.txt", "umbrella\n"), ("rail-pass.pdf", "%PDF-1.4\n")] {
        let path = out.join(name);
        std::fs::write(&path, body).unwrap();
        reply.push_str(&format!("\n- [{name}]({})", path.display()));
    }
    reply.push_str("\n\nSources: [Kyoto City guide](https://kyoto.travel/en/), [JR West rail passes](https://www.westjr.co.jp/global/en/), [Japan weather](https://www.jma.go.jp/jma/indexe.html)");
    let session = library.create_session(None, Some("Kyoto trip files")).unwrap();
    let mut history = History::default();
    history.turns.push(mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "Put together the trip files".into(), model: "m".into(),
        entries: vec![Entry::Assistant { continuation: None, text: reply, calls: vec![] }], status: mercury_engine::Status::Complete });
    mercury_engine::restore_conversation(&session.directory, serde_json::to_value(&history).unwrap()).unwrap();
    library.touch_session(&session.id).unwrap();
}

/// Seeds MERCURY_DATA_DIR with one chat whose reply produced an HTML page,
/// for verifying the native preview on a real window (webview.rs).
#[test]
#[ignore = "writes a demo library for manual webview verification"]
fn seed_html_artifact() {
    let data = PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").expect("Set MERCURY_DATA_DIR"));
    let site = data.join("site"); std::fs::create_dir_all(&site).unwrap();
    std::fs::write(data.join("outside.html"), "<h1>OUTSIDE — should never load</h1>").unwrap();
    std::fs::write(site.join("report.html"), r#"<!doctype html><html><body style="background:#0e0e23;color:#e8e8f0;font:16px -apple-system;padding:32px">
<h1 style="color:#8585ff">Mercury HTML preview</h1><p id="js">JavaScript: not run</p>
<p><a href="https://example.com/">External link (offered, not loaded)</a></p>
<p><a href="../outside.html">Link outside the folder (blocked)</a></p>
<script>document.getElementById('js').textContent='JavaScript: running inside the sandboxed preview';
setTimeout(()=>{ try { window.open('https://popup.example/'); } catch(e) {} }, 300);</script></body></html>"#).unwrap();
    let library = Library::open(&data).unwrap();
    let session = library.create_session(None, Some("HTML report")).unwrap();
    let mut history = History::default();
    history.turns.push(mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "make a report".into(), model: "m".into(),
        entries: vec![Entry::Assistant { continuation: None, text: format!("Here it is: [report.html]({})", site.join("report.html").display()), calls: vec![] }], status: mercury_engine::Status::Complete });
    mercury_engine::restore_conversation(&session.directory, serde_json::to_value(&history).unwrap()).unwrap();
    library.touch_session(&session.id).unwrap();
}

/// This round's new surfaces: Accounts providers, HUD, plugin cards, group chats.
#[tokio::test]
#[ignore = "writes PNG captures of the round-two screens"]
async fn capture_round_two() {
    {
        let mut fonts = iced::advanced::graphics::text::font_system().write().unwrap();
        for bytes in [include_bytes!("../assets/fonts/codicon.ttf").as_slice(), welcome::FONT_BYTES, appearance::MONO_FONT_BYTES, appearance::UI_FONT_FILES[0], appearance::UI_FONT_FILES[1], appearance::UI_FONT_FILES[2], appearance::UI_FONT_FILES[3]] {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    }
    let (mut app, _) = Mercury::new();
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None).await.unwrap();
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    app.screen = Screen::Provider; app.settings_view = settings::View::Accounts;
    shoot(&app, &mut renderer, "30-accounts").await;
    let _ = app.update(Message::Account(accounts::Action::ToggleAll));
    shoot(&app, &mut renderer, "31-accounts-all").await;
    // Group chats: two bots, a group, its chat.
    app.screen = Screen::Chat;
    for name in ["Ada", "Grace"] { let _ = app.update(Message::Bot(bots::Action::New)); let _ = app.update(Message::Bot(bots::Action::Name(name.into()))); let _ = app.update(Message::Bot(bots::Action::Save)); }
    let _ = app.update(Message::Bot(bots::Action::NewGroup));
    let _ = app.update(Message::Bot(bots::Action::GroupName("Pair review".into())));
    let _ = app.update(Message::Bot(bots::Action::GroupMember("ada".into(), true)));
    let _ = app.update(Message::Bot(bots::Action::GroupMember("grace".into(), true)));
    shoot(&app, &mut renderer, "32-group-new").await;
    let _ = app.update(Message::Bot(bots::Action::SaveGroup));
    assert!(app.current.as_ref().and_then(|c| c.bot.as_deref()).is_some_and(|b| b.starts_with("group:")), "creating a group opens its chat");
    let _ = app.update(Message::Bot(bots::Action::Roster(true)));
    shoot(&app, &mut renderer, "33-group-chat").await;
    let _ = app.update(Message::Bot(bots::Action::Roster(false)));
    // HUD
    app.screen = Screen::Chat;
    shoot_element(app.hud_view(), &app, &mut renderer, "34-hud").await;
    // Plugins
    let _ = app.update(Message::Navigate(Screen::Tools));
    let _ = app.update(Message::Capability(capabilities::Action::Show(capabilities::Page::Plugins)));
    let _ = app.update(Message::Capability(capabilities::Action::Search("aave".into())));
    shoot(&app, &mut renderer, "35-plugins").await;
}

/// Round three: Webhooks, Profiles, Star map.
#[tokio::test]
#[ignore = "writes PNG captures of the round-three screens"]
async fn capture_round_three() {
    {
        let mut fonts = iced::advanced::graphics::text::font_system().write().unwrap();
        for bytes in [include_bytes!("../assets/fonts/codicon.ttf").as_slice(), welcome::FONT_BYTES, appearance::MONO_FONT_BYTES, appearance::UI_FONT_FILES[0], appearance::UI_FONT_FILES[1], appearance::UI_FONT_FILES[2], appearance::UI_FONT_FILES[3]] {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    }
    let (mut app, _) = Mercury::new();
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None).await.unwrap();
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    let _ = app.update(Message::Navigate(Screen::Webhooks));
    let _ = app.update(Message::Webhook(webhooks::Action::New));
    let _ = app.update(Message::Webhook(webhooks::Action::Name("github-push".into())));
    let _ = app.update(Message::Webhook(webhooks::Action::Prompt("Summarize the pushed commits".into())));
    let _ = app.update(Message::Webhook(webhooks::Action::Events("push".into())));
    let _ = app.update(Message::Webhook(webhooks::Action::Create));
    shoot(&app, &mut renderer, "40-webhooks").await;
    let _ = app.update(Message::Navigate(Screen::Profiles));
    let _ = app.update(Message::Profile(profiles::Action::New));
    let _ = app.update(Message::Profile(profiles::Action::NewName("work".into())));
    let _ = app.update(Message::Profile(profiles::Action::Create));
    shoot(&app, &mut renderer, "41-profiles").await;
    let root = app.library.as_ref().unwrap().root().to_owned();
    std::fs::create_dir_all(root.join("memories")).unwrap();
    std::fs::write(root.join("memories/MEMORY.md"), "Prefers concise answers\n§\nBuilding the Rust Mercury desktop").unwrap();
    let _ = app.update(Message::Navigate(Screen::Starmap));
    let first = app.starmap_first();
    let _ = app.update(Message::Starmap(starmap::Action::Select(first)));
    shoot(&app, &mut renderer, "42-starmap").await;
}

/// Routines: template gallery and a template's blanks.
#[tokio::test]
#[ignore = "writes PNG captures of the Routines page"]
async fn capture_routines() {
    {
        let mut fonts = iced::advanced::graphics::text::font_system().write().unwrap();
        for bytes in [include_bytes!("../assets/fonts/codicon.ttf").as_slice(), welcome::FONT_BYTES, appearance::MONO_FONT_BYTES, appearance::UI_FONT_FILES[0], appearance::UI_FONT_FILES[1], appearance::UI_FONT_FILES[2], appearance::UI_FONT_FILES[3]] {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    }
    let (mut app, _) = Mercury::new();
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None).await.unwrap();
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    app.screen = Screen::Cron;
    let _ = app.scheduled.update(scheduled::Action::New, app.config.clone());
    shoot(&app, &mut renderer, "50-routines-templates").await;
    let _ = app.scheduled.update(scheduled::Action::TemplateSearch("brief".into()), app.config.clone());
    shoot(&app, &mut renderer, "50b-routines-templates-search").await;
    let _ = app.scheduled.update(scheduled::Action::TemplateSearch(String::new()), app.config.clone());
    let i = routines::TEMPLATES.iter().position(|t| t.key == "news-digest").unwrap();
    let _ = app.scheduled.update(scheduled::Action::TemplatePick(i), app.config.clone());
    shoot(&app, &mut renderer, "51-routines-template-form").await;
    app.artwork = Some(shell_art::Artwork::Ascend);
    app.dark = true;
    let _ = app.update(Message::Navigate(Screen::Chat));
    starter::note_finished(&mut app, "a");
    starter::note_finished(&mut app, "b");
    shoot(&app, &mut renderer, "52-dark-check-in").await;
    // Shown without touching the shared data folder the other captures read.
    app.onboarding.kind = onboarding::Kind::Rename;
    app.onboarding.open = true;
    shoot(&app, &mut renderer, "53-dark-rename-splash").await;
    app.onboarding.open = false;
    app.config = app.portal_config();
    app.portal_connected = false;
    app.free_tier.status = None;
    app.starter.held = Some("Plan a three-day trip to Kyoto in spring".into());
    shoot(&app, &mut renderer, "54-dark-held-message").await;
    app.starter.held = None;
    let _ = app.update(Message::UsageStats(usage_stats::Action::Review));
    shoot(&app, &mut renderer, "55-dark-usage-stats").await;
    let _ = app.update(Message::UsageStats(usage_stats::Action::Close));
}

/// The HUD band takes clicks and typing like the main window's composer.
#[tokio::test]
async fn model_id_remains_usable_when_settings_shrink() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    use iced::{Event, Rectangle, keyboard, mouse};
    use iced_core::widget::{
        Id,
        operation::{self, Focusable, Operation},
    };
    use iced_runtime::{UserInterface, user_interface::Cache};

    #[derive(Default)]
    struct Controls {
        input: Option<(Rectangle, bool)>,
        apply: Option<Rectangle>,
    }

    impl Operation for Controls {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
            if id.is_some_and(|id| *id == Id::new(models::MODEL_ID_INPUT)) {
                self.input = Some((bounds, state.is_focused()));
            }
        }

        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, value: &str) {
            if value == "Use ID" {
                self.apply = Some(bounds);
            }
        }
    }

    let (mut app, _) = Mercury::new();
    app.onboarding.open = false;
    app.screen = Screen::Provider;
    app.config.model = "original-model".into();
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)
        .await
        .unwrap();
    let mut ui = UserInterface::build(
        app.view(),
        iced::Size::new(900.0, 620.0),
        Cache::new(),
        &mut renderer,
    );
    let id = Id::new(models::MODEL_ID_INPUT);
    ui.operate(&renderer, &mut operation::focusable::focus(id.clone()));
    ui.operate(&renderer, &mut operation::text_input::select_all(id));

    ui = ui.relayout(iced::Size::new(600.0, 620.0), &mut renderer);
    let mut clipboard = iced_core::clipboard::Null;
    let mut messages = Vec::new();
    let key = |value: &str| Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(value.into()),
            modified_key: keyboard::Key::Character(value.into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(value.into()),
            repeat: false,
        });
    let _ = ui.update(
        &[key("x")],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard,
        &mut messages,
    );
    assert!(
        matches!(messages.as_slice(), [Message::Model(model)] if model == "x"),
        "typing after resize replaces the selection",
    );

    let minimum = iced::Size::new(400.0 / 1.25, 620.0 / 1.25);
    ui = ui.relayout(minimum, &mut renderer);
    let mut controls = Controls::default();
    ui.operate(&renderer, &mut controls);
    let (input, focused) = controls.input.expect("Model ID input");
    let apply = controls.apply.expect("Use ID label");
    assert!(focused);
    assert!(input.width > 0.0 && input.x + input.width <= minimum.width, "{input:?}");
    assert!(apply.width >= 20.0 && apply.x + apply.width <= minimum.width, "{apply:?}");
    ui.operate(&renderer, &mut operation::text_input::select_all(Id::new(models::MODEL_ID_INPUT)));
    messages.clear();
    let _ = ui.update(
        &[key("y")],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard,
        &mut messages,
    );
    assert!(matches!(messages.as_slice(), [Message::Model(model)] if model == "y"));

    messages.clear();
    let _ = ui.update(
        &[
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(apply.center()),
        &mut renderer,
        &mut clipboard,
        &mut messages,
    );
    assert!(matches!(
        messages.as_slice(),
        [Message::Models(models::Action::ApplyProvider(false))]
    ));
}

#[tokio::test]
async fn hud_band_takes_clicks_and_typing() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    use iced::{Point, keyboard, mouse, Event as E};
    let (mut app, _) = Mercury::new();
    app.onboarding.open = false;
    app.hud.on = true;
    let id = iced::window::Id::unique();
    app.hud.window = Some(id);
    {
        let mut fonts = iced::advanced::graphics::text::font_system().write().unwrap();
        for bytes in appearance::UI_FONT_FILES {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    }
    let mut renderer = <iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None).await.unwrap();
    let size = iced::Size::new(super::hud::WIDTH, super::hud::HEIGHT);
    let mut cache = iced_runtime::user_interface::Cache::new();
    let mut clipboard = iced_core::clipboard::Null;
    let mut send = |app: &mut Mercury, cache: &mut iced_runtime::user_interface::Cache, renderer: &mut iced::Renderer, at: Point, events: Vec<E>| -> Vec<Message> {
        let mut ui = iced_runtime::UserInterface::build(app.view_window(id), size, std::mem::take(cache), renderer);
        let mut out = vec![];
        let _ = ui.update(&events, mouse::Cursor::Available(at), renderer, &mut clipboard, &mut out);
        *cache = ui.into_cache();
        for m in &out { let _ = app.update(m.clone()); }
        out
    };
    let press = |at| vec![E::Mouse(mouse::Event::CursorMoved { position: at }), E::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), E::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))];
    use iced_core::widget::{Id, operation::{Focusable, Operation}};
    struct ComposerBounds(Option<iced::Rectangle>);
    impl Operation for ComposerBounds {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: iced::Rectangle, _: &mut dyn Focusable) {
            if id.is_some_and(|id| *id == Id::new(COMPOSER_ID)) {
                self.0 = Some(bounds);
            }
        }
    }
    let mut bounds = ComposerBounds(None);
    iced_runtime::UserInterface::build(app.view_window(id), size, Default::default(), &mut renderer)
        .operate(&renderer, &mut bounds);
    let editor = bounds.0.expect("HUD editor bounds");
    let composer = editor.center();
    let clicked = send(&mut app, &mut cache, &mut renderer, composer, press(composer));
    eprintln!("click composer -> {:?}", clicked);
    let key = |c: &str| E::Keyboard(keyboard::Event::KeyPressed { key: keyboard::Key::Character(c.into()), modified_key: keyboard::Key::Character(c.into()), physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified), location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(), text: Some(c.into()), repeat: false });
    let typed = send(&mut app, &mut cache, &mut renderer, composer, vec![key("h"), key("i")]);
    eprintln!("typed -> {:?} composer={:?}", typed, app.composer.text());
    assert_eq!(app.composer.text().trim(), "hi", "typing lands in the HUD composer");
    // Find the + button and the model control by pressing along the composer row.
    let shots = std::env::var_os("MERCURY_SHOTS").map(PathBuf::from);
    let shot = |app: &Mercury, renderer: &mut iced::Renderer, name: &str| {
        let Some(out) = &shots else { return };
        let theme = ui::theme_for(app.dark);
        let mut ui = iced_runtime::UserInterface::build(app.view_window(id), size, iced_runtime::user_interface::Cache::new(), renderer);
        ui.draw(renderer, &theme, &iced_core::renderer::Style { text_color: theme.palette().text }, mouse::Cursor::Unavailable);
        let pixels = Headless::screenshot(renderer, iced::Size::new(size.width as u32, size.height as u32), 1.0, iced::Color::WHITE);
        image::save_buffer(out.join(format!("{name}.png")), &pixels, size.width as u32, size.height as u32, image::ColorType::Rgba8).unwrap();
    };
    let mut plus = None;
    let foot = editor.y + editor.height;
    'find: for y in [composer.y, foot + 12.0, foot + 18.0, foot + 24.0] { for x in (12..120).step_by(4) {
        let at = Point::new(x as f32, y);
        let out = send(&mut app, &mut cache, &mut renderer, at, press(at));
        if out.iter().any(|m| matches!(m, Message::ToggleAttach)) { plus = Some(at); break 'find; }
        if !out.is_empty() { app.attach_menu = false; }
    } }
    assert!(plus.is_some(), "the + button is pressable in the HUD");
    assert!(app.attach_menu, "the + menu is open");
    shot(&app, &mut renderer, "hud-plus-menu");
    let mut model = None;
    'model: for y in [editor.y - 14.0, editor.y - 19.0, editor.y - 24.0, composer.y] { for x in (465..size.width as usize - 20).rev().step_by(3) {
        let at = Point::new(x as f32, y);
        let out = send(&mut app, &mut cache, &mut renderer, at, press(at));
        if out.iter().any(|m| matches!(m, Message::Models(_) | Message::Reasoning(_))) { model = Some((at, format!("{out:?}"))); break 'model; }
    } }
    eprintln!("model control -> {model:?} picker={} anchor={:?}", app.models.picker, app.reasoning.anchor);
    assert!(model.is_some(), "the model control is pressable in the HUD");
    if app.reasoning.anchor.is_none() && !app.models.picker { app.reasoning.anchor = Some(iced::Rectangle { x: 520.0, y: 40.0, width: 60.0, height: 22.0 }); }
    shot(&app, &mut renderer, "hud-model-menu");
    app.reasoning.anchor = None;
    app.models.picker = true;
    shot(&app, &mut renderer, "hud-model-picker");
    app.models.picker = false;
    app.attach_menu = false;
    let leave = Point::new(super::hud::WIDTH - 22.0, 15.0);
    let left = send(&mut app, &mut cache, &mut renderer, leave, press(leave));
    eprintln!("leave -> {:?}", left);
    assert!(left.iter().any(|m| matches!(m, Message::Hud(super::hud::Action::Toggle))), "the leave button works");
}
