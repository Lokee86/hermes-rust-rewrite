//! Native port of official Settings/Providers geometry and copy.
//!
//! References at Mercury 0284ce17: app/settings/index.tsx, primitives.tsx,
//! app/overlays/overlay-{view,split-layout,breadcrumb-header}.tsx,
//! components/onboarding/{providers,flow}.tsx and i18n/en{,_onboarding}.ts.
//! Tabler outline icon paths are from tabler/tabler-icons (MIT).
use crate::i18n::tr;
use crate::appearance::text;
use super::{Mercury, Message, Screen, focus_order, ui};
use iced::{
    Alignment, Border, Color, Element, Fill, Font, Length, Padding,
    widget::{
        Space, button, column, container, image, responsive, row, scrollable, svg, text_input,
    },
};

pub(super) const SEARCH_INPUT: &str = "settings-search";
pub(super) const PROVIDER_MODEL_INPUT: &str = "settings-provider-model-id";
pub(super) const PROVIDER_API_KEY_INPUT: &str = "settings-provider-api-key";
pub(super) const PROVIDER_ENDPOINT_NAME_INPUT: &str = "settings-provider-endpoint-name";
pub(super) const PROVIDER_BASE_URL_INPUT: &str = "settings-provider-base-url";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum View {
    #[default]
    Models,
    Accounts,
    ApiKeys,
    CustomEndpoints, Chat, Workspace, Safety, Memory, Advanced, Sessions, Appearance, Shortcuts, Notifications, Gateways, Teams, Backup, Voice, About, Vault, Billing,
}

impl View {
    fn selected(self, page: Self, importing: bool) -> bool {
        !importing && self == page
    }

    /// Where Usage leads: account billing, or the model page with its usage meters without the plugin.
    pub(super) fn usage(app: &Mercury) -> Self {
        if app.billing.enabled() { Self::Billing } else { Self::Models }
    }
}

/// The settings button restores the selected page without a SettingsView message.
pub(super) fn reopen(app: &mut Mercury) -> iced::Task<Message> {
    super::billing::sync(app);
    app.portal_connected = mercury_engine::portal::is_available();
    if app.settings_view == View::Billing {
        return super::billing::update(app, super::billing::Action::Refresh);
    }
    iced::Task::none()
}

pub(super) fn provider(app: &Mercury) -> Element<'_, Message> {
    page_frame(responsive(move |size| shell(app, size.width, false)))
}

pub(super) fn imports(app: &Mercury) -> Element<'_, Message> {
    page_frame(responsive(move |size| shell(app, size.width, true)))
}

fn page_frame<'a>(page: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(page).id(focus_order::PAGE).width(Fill).height(Fill).into()
}

pub(super) fn page(app: &Mercury, view: View, compact: bool) -> (&'static str, Element<'_, Message>) {
    match view {
        View::Models => (
            tr("Model"),
            settings_content(column![
                super::models::model_rows(app, compact),
                super::models::fallbacks::view(app),
            ].spacing(16).into()),
        ),
        View::About=>(tr("About"),about(app)),
        View::Billing=>(tr("Billing"),super::billing::view(app)),
        View::Vault=>(tr("Credential Vault"),super::vault::view(app)),
        View::Voice=>(tr("Voice"),super::voice::view(app)),
        View::Notifications=>(tr("Notifications"),super::notifications::view(app)),
        View::Gateways=>(tr("Gateways"),super::connections::view(app)),
        View::Teams=>(tr("Teams"),super::teams::view(app)),
        View::Backup=>(tr("Backup"),super::backup::view(app)),
        View::Appearance=>(tr("Appearance"),super::appearance::view(app)),
        View::Shortcuts=>(tr("Keyboard Shortcuts"),super::shortcuts::view(app)),
        page @ (View::Chat|View::Workspace|View::Safety|View::Memory|View::Advanced|View::Sessions) =>{
            let title=match page{View::Chat=>tr("Chat"),View::Workspace=>tr("Workspace"),View::Safety=>tr("Safety"),View::Memory=>tr("Memory & Context"),View::Advanced=>tr("Advanced"),_=>tr("Sessions")};
            (title, super::profile_settings::view(app,page))
        }
        View::Accounts => (tr("Accounts"), accounts(app)),
        View::ApiKeys => (tr("API keys"), api_keys(app)),
        View::CustomEndpoints => (tr("Custom Endpoints"), endpoints(app)),
    }
}

/// The redesign's Settings page (settings/index.tsx in the portal shell,
/// portal-pages.css, portal-layout.css): a page nav panel with the "Settings"
/// title in the display face and 40px rows, then a 640px column with the page H1.
fn shell(app: &Mercury, width: f32, importing: bool) -> Element<'_, Message> {
    const SIDEBAR_WIDTH: f32 = 260.0;
    const COMPACT_WIDTH: f32 = 720.0;

    let p = ui::palette(app.dark);
    let compact = width < COMPACT_WIDTH;
    let show_navigation = compact && app.settings_navigation_open;
    let view = if app.portal_starting || app.portal_login.is_some() {
        View::Accounts
    } else {
        app.settings_view
    };
    // Keep the page at the same child index when the sidebar is collapsed.
    let (panel, hairline): (Element<'_, Message>, Element<'_, Message>) = if compact {
        (Space::new().into(), Space::new().into())
    } else {
        (
            container(navigation(app, view, importing))
                .width(SIDEBAR_WIDTH)
                .height(Fill)
                .style(move |_| container::Style {
                    background: Some(p.sidebar.into()),
                    ..Default::default()
                })
                .into(),
            container(Space::new().width(1).height(Fill))
                .style(move |_| container::Style {
                    background: Some(p.border.into()),
                    ..Default::default()
                })
                .into(),
        )
    };
    let nav_button: Element<'_, Message> = if compact {
        let (glyph, label) = if show_navigation {
            ("arrow-left", tr("Back"))
        } else {
            ("layout-sidebar-left", tr("Settings"))
        };
        button(
            row![
                ui::icon(glyph, 14, p.foreground),
                text(label).size(13).color(p.foreground),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .on_press(Message::ToggleSettingsNavigation)
        .padding(6)
        .style(button::text)
        .into()
    } else {
        Space::new().into()
    };
    let close = button(icon("x", 16.0, p.muted))
        .on_press(Message::Navigate(Screen::Chat))
        .padding(6)
        .style(button::text);
    let body = if show_navigation {
        navigation(app, view, importing)
    } else {
        let (title, content) = if importing {
            (
                tr("Import"),
                app.imports
                    .view(app.project.as_ref(), app.import_blocker())
                    .map(Message::Import),
            )
        } else {
            page(app, view, compact)
        };
        let title = text(title)
            .size(40)
            .font(super::appearance::DISPLAY_FONT)
            .line_height(1.1);
        let column_body = column![
            container(title).padding([0, 32]),
            Space::new().height(32),
            content,
        ]
        .height(Fill)
        .max_width(640);
        container(column_body)
            .center_x(Fill)
            .padding(Padding {
                top: if compact { 20.0 } else { 60.0 },
                ..Padding::ZERO
            })
            .height(Fill)
            .into()
    };
    let main = column![
        row![nav_button, Space::new().width(Fill), close]
            .align_y(Alignment::Center)
            .padding(Padding {
                top: 10.0,
                right: 12.0,
                left: 12.0,
                ..Padding::ZERO
            }),
        body,
    ]
    .width(Fill)
    .height(Fill);
    let background = if app.artwork.is_some() {
        super::shell_art::roles::stage_veil(app.dark)
    } else {
        p.background
    };
    container(row![panel, hairline, main])
        .width(Fill)
        .height(Fill)
        .style(move |_| container::Style {
            background: Some(background.into()),
            text_color: Some(p.foreground),
            ..Default::default()
        })
        .into()
}

#[test]
fn only_the_current_settings_page_is_selected_outside_import() {
    assert!(View::Billing.selected(View::Billing, false));
    assert!(!View::Accounts.selected(View::Billing, false));
    assert!(!View::Billing.selected(View::Billing, true));
}

#[cfg(test)]
#[test]
fn import_is_visible_under_sessions_and_searchable_from_other_settings() {
    use crate::i18n::{Language, activate};
    use crate::interaction_tests::{element_texts, isolated_ui_test};
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        for (language, label) in [(Language::Simplified, "导入"), (Language::Traditional, "匯入")] {
            activate(Some(language));
            for (view, importing, search, visible) in [
                (View::Appearance, false, "", false),
                (View::Sessions, false, "", true),
                (View::Appearance, true, "", true),
                (View::Appearance, false, label, true),
                (View::Appearance, false, "import", true),
                (View::Sessions, false, "unrelated", false),
            ] {
                app.settings_query = search.into();
                let labels = element_texts(navigation(&app, view, importing));
                assert_eq!(labels.iter().any(|s| s == label), visible, "{view:?} {search}");
            }
        }
    });
}

fn navigation<'a>(app: &'a Mercury, view: View, importing: bool) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let query = app.settings_query.trim().to_lowercase();
    let visible = |label: &str| query.is_empty() || label.to_lowercase().contains(&query);
    let mut nav = column![].spacing(4);
    let push = |nav: iced::widget::Column<'a, Message>, glyph: &'static str, name: &'static str, keywords: &str, active: bool, nested: bool, message: Message| {
        if [name, keywords, tr(name), tr(keywords)].into_iter().any(visible) {
            nav.push(nav_item(glyph, tr(name), active, nested, message, app.dark))
        } else { nav }
    };
    // Section order of SECTIONS + navGroups in settings/index.tsx.
    nav = push(nav, "cpu", "Model", "models provider", view.selected(View::Models, importing), false, Message::SettingsView(View::Models));
    for (page, name, glyph, keywords) in [
        (View::Chat, "Chat", "comment", "behavior personality timezone"),
        (View::Appearance, "Appearance", "palette", "display color light dark system theme typeface backdrop font size zoom reopen language"),
        (View::Workspace, "Workspace", "folder", "files projects working directory"),
        (View::Safety, "Safety", "shield", "approval timeout permissions"),
        (View::Memory, "Memory & Context", "brain", "memory provider Reliquary Markdown notes external MCP user profile character limit"),
        (View::Voice, "Voice", "mic", "dictation speech microphone read aloud"),
        (View::Advanced, "Advanced", "settings", "runtime output keep awake"),
        (View::Vault, "Credential Vault", "key", "password login credential domain"),
        (View::Notifications, "Notifications", "bell", "approval needed response ready turn failed mute sounds"),
        #[cfg(feature = "portal-billing")]
        (View::Billing, "Billing", "card", "account credit balance spending payment method"),
    ] {
        if page != View::Billing || app.billing.enabled() {
            nav = push(nav, glyph, name, keywords, view.selected(page, importing), false, Message::SettingsView(page));
        }
    }
    let providers = matches!(view, View::Accounts | View::ApiKeys | View::CustomEndpoints);
    // While its pages are listed beneath it, the selected page carries the highlight, not the group.
    nav = push(nav, "bolt", "Providers", "accounts api keys custom endpoints", false, false, Message::SettingsView(View::Accounts));
    if providers || !query.is_empty() {
        for (glyph, name, page) in [("account", "Accounts", View::Accounts), ("key", "API keys", View::ApiKeys), ("globe", "Custom Endpoints", View::CustomEndpoints)] {
            nav = push(nav, glyph, name, "providers", view.selected(page, importing), true, Message::SettingsView(page));
        }
    }
    nav = push(nav, "globe", "Gateways", "local gateway connection", view.selected(View::Gateways, importing), false, Message::SettingsView(View::Gateways));
    nav = push(nav, "account", "Teams", "members roles permissions audit", view.selected(View::Teams, importing), false, Message::SettingsView(View::Teams));
    nav = push(nav, "keyboard", "Keyboard Shortcuts", "keybinds hotkeys", view.selected(View::Shortcuts, importing), false, Message::SettingsView(View::Shortcuts));
    nav = push(nav, "archive", "Sessions", "archived import", view.selected(View::Sessions, importing), false, Message::SettingsView(View::Sessions));
    if importing || view == View::Sessions || !query.is_empty() {
        nav = push(nav, "archive", "Import", "sessions", importing, true, Message::Navigate(Screen::Import));
    }
    nav = push(nav, "archive", "Backup", "export restore data transfer", view.selected(View::Backup, importing), false, Message::SettingsView(View::Backup));
    nav = push(nav, "info", "About", "version updates", view.selected(View::About, importing), false, Message::SettingsView(View::About));
    let search = row![
        icon("search", 14.0, p.muted),
        text_input(tr("Search settings..."), &app.settings_query).id(SEARCH_INPUT).on_input(Message::SettingsSearch).size(13).padding([6, 0])
            .style(move |theme, status| { let mut style = text_input::default(theme, status); style.background = Color::TRANSPARENT.into();
                style.border.width = 0.0; style.value = p.foreground; style.placeholder = p.muted; style }),
    ].spacing(8).align_y(Alignment::Center);
    // Title 30px in and down, rows on the 20px inset, 56px from the title row.
    let head = column![
        container(text(tr("Settings")).size(30).font(super::appearance::DISPLAY_FONT).line_height(1.2)).padding(Padding { left: 10.0, ..Padding::ZERO }),
        container(search).padding([0, 12]),
    ].spacing(14);
    let nav = scrollable(nav).height(Fill).direction(scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(3).scroller_width(3).margin(0)))
        .style(move |theme, status| { let mut style = scrollable::default(theme, status);
            style.vertical_rail.scroller.background = p.ink(0.12).into(); style.vertical_rail.background = None; style });
    container(column![head, Space::new().height(20), nav])
        .padding(Padding { top: 30.0, right: 20.0, bottom: 16.0, left: 20.0 })
        .width(Fill)
        .height(Fill)
        .into()
}

fn accounts(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let connected = app.portal_connected;
    let mut content = column![
        row![section_heading("key", tr("Connect an account"), app.dark), Space::new().width(Fill), button(text(tr("Have an API key instead?")).size(12)).on_press(Message::SettingsView(View::ApiKeys)).style(button::text)].align_y(Alignment::Center),
        text(tr("Sign in with a subscription — no API key to copy. Mercury runs the browser sign-in for you, right here in the app.")).size(12).color(p.muted).line_height(1.5),
        Space::new().height(1),
    ].spacing(10);
    if let Some(banner)=&app.banner{content=content.push(text(banner.text.as_str()).size(13).color(if banner.error{Color::from_rgb8(192,71,72)}else{p.muted}));}
    let badge = container(
        text(if connected {
            tr("✓ Connected")
        } else {
            tr("RECOMMENDED")
        })
        .size(if connected { 11 } else { 10 })
        .font(semibold())
        .color(if connected { p.accent } else { p.background }),
    )
    .padding([3, 7])
    .style(move |_| container::Style {
        background: Some(
            if connected {
                Color {
                    a: 0.10,
                    ..p.accent
                }
            } else {
                p.accent
            }
            .into(),
        ),
        ..Default::default()
    });
    let featured = button(
        row![
            column![
                row![
                    image(ui::static_image(
                        include_bytes!("../assets/apple-touch-icon.png").as_slice()
                    ))
                    .width(20)
                    .height(20),
                    text("Nous Portal").size(14).font(semibold()),
                    badge
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(tr("One subscription, 300+ frontier models — the recommended way to run Mercury"))
                    .size(12)
                    .color(p.muted)
                    .line_height(1.5),
            ]
            .spacing(5)
            .width(Fill),
            icon("chevron", 16.0, p.accent),
        ]
        .spacing(16)
        .align_y(Alignment::Center),
    )
    .on_press_maybe(
        (!app.running && !app.portal_starting && app.portal_login.is_none()).then_some(
            if connected {
                Message::ChoosePortal(true)
            } else {
                Message::PortalStart
            },
        ),
    )
    .padding([10, 12])
    .width(Fill)
    .style(move |_, status| button::Style {
        background: Some(
            Color {
                a: if status == button::Status::Hovered {
                    0.10
                } else {
                    0.06
                },
                ..p.accent
            }
            .into(),
        ),
        text_color: p.foreground,
        border: Border {
            color: Color {
                a: 0.30,
                ..p.accent
            },
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    });
    content = content.push(featured);
    if let Some(login) = &app.portal_login {
        content = content.push(Space::new().height(15));
        content = content.push(text(tr("Sign in with Nous Portal")).size(14).font(semibold()));
        content = content.push(
            text(tr("We opened Nous Portal in your browser. Enter this code there:"))
                .size(13)
                .color(p.muted),
        );
        let mut cells = row![].spacing(6).align_y(Alignment::Center);
        for character in login.user_code.chars() {
            if character == '-' || character == ' ' {
                cells = cells.push(container(text("–").size(18).color(p.muted)).width(6));
            } else {
                cells = cells.push(
                    container(text(character.to_string()).size(20).font(Font::MONOSPACE))
                        .width(40)
                        .height(40)
                        .center_x(40)
                        .center_y(40)
                        .style(move |_| container::Style {
                            border: Border {
                                color: p.border,
                                width: 1.0,
                                radius: 6.0.into(),
                            },
                            ..Default::default()
                        }),
                );
            }
        }
        content = content.push(
            container(
                button(cells)
                    .on_press(Message::Copy(login.user_code.clone()))
                    .style(button::text),
            )
            .width(Fill)
            .center_x(Fill),
        );
        content = content.push(
            row![
                button(text(tr("Re-open verification page")).size(12))
                    .on_press(Message::Link(login.verification_url.clone()))
                    .style(button::text),
                Space::new().width(Fill),
                text(tr("Waiting for you to authorize..."))
                    .size(12)
                    .color(p.muted),
                button(text(tr("Cancel")).size(12))
                    .on_press(Message::PortalCancel)
                    .style(button::text),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );
    } else if app.portal_starting {
        content = content.push(
            text(tr("Starting sign-in for Nous Portal..."))
                .size(13)
                .color(p.muted),
        );
    } else if connected && app.is_portal() {
        content = content.push(Space::new().height(12));
        content = content.push(text(tr("Nous Portal connected")).size(14).font(semibold()));
        content = content.push(text(tr("Default model")).size(12).color(p.muted));
        content = content.push(text(&app.config.model).size(14).font(Font::MONOSPACE));
        content = content.push(
            row![
                button(text(tr("Change")).size(12))
                    .on_press(Message::SettingsView(View::Models))
                    .style(button::text),
                button(text(tr("Begin")).size(13))
                    .on_press(Message::SaveProvider)
                    .padding([7, 16])
            ]
            .spacing(12),
        );
    }
    content = content.push(Space::new().height(10));
    #[cfg(feature = "portal-billing")]
    if app.library.is_some() {
        content = content.push(card_row(
            tr("Show Portal billing and free-tier offers"),
            tr("Show your balance, billing shortcuts and free-tier sign-in prompts in this profile."),
            switch(app.billing.enabled(), |on| Message::Billing(super::billing::Action::SetEnabled(on)), app.dark),
            app.dark,
        ));
    }
    content = content.push(super::accounts::view(app));
    if connected {
        content=content.push(button(text(if app.models.disconnecting {tr("Disconnecting…")} else {tr("Disconnect Nous Portal")}).size(12)).on_press_maybe((!app.running && !app.models.disconnecting).then_some(Message::Models(super::models::Action::Disconnect))).padding([7,10]).style(button::text));
    }
    if let Some(error)=&app.models.error {content=content.push(text(error).size(12).color(p.muted));}
    settings_content(content.into())
}

fn api_key_editor_style(dark: bool) -> container::Style {
    let p = ui::palette(dark);
    container::Style {
        background: Some(p.ink(0.02).into()),
        border: Border { color: p.ink(0.08), width: 1.0, radius: 8.0.into() },
        ..Default::default()
    }
}

fn api_key_editor_header<'a>(
    app: &'a Mercury,
    endpoint: &'a mercury_engine::credentials::EndpointProfile,
) -> Element<'a, Message> {
    if super::models::builtin_api_key_provider(endpoint.kind, &endpoint.base_url).is_some() {
        let p = ui::palette(app.dark);
        let editable = endpoint_inputs_editable(app.running);
        row![
            text(super::models::endpoint_display_name(endpoint)).size(14).font(semibold()),
            Space::new().width(Fill),
            text(tr("In use")).size(11).color(p.muted),
            button(text(tr("Remove")).size(11))
                .on_press_maybe(editable.then_some(Message::Models(
                    super::models::Action::RemoveEndpoint(endpoint.id.clone()),
                )))
                .padding([2, 6])
                .style(button::text),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    } else {
        super::models::endpoint_row(app, endpoint)
    }
}

fn api_key_editor(app: &Mercury) -> Element<'_, Message> {
    use super::models::Action;
    let p = ui::palette(app.dark);
    let mut section = column![].spacing(10);
    if let Some(endpoint) = super::models::selected_endpoint_profile(app) {
        section = section.push(api_key_editor_header(app, endpoint));
    } else {
        section = section.push(text(super::models::provider_label(app)).size(14).font(semibold()));
    }
    if app.config.kind.is_plugin() {
        section = section.push(text(tr("API usage is billed separately. Subscription logins and automatic fallback are disabled.")).size(12).color(p.muted));
    }
    let key = text_input(tr("Paste API key"), &app.config.api_key).id(PROVIDER_API_KEY_INPUT).secure(true).padding(9).size(13);
    let model = text_input(tr("Model ID"), &app.config.model).id(PROVIDER_MODEL_INPUT).padding(9).size(13);
    let name = text_input(tr("Endpoint name"), &app.models.endpoint_name).id(PROVIDER_ENDPOINT_NAME_INPUT).padding(9).size(13);
    let editable = endpoint_inputs_editable(app.running);
    let key = focus_order::editable(key, editable.then_some(Message::ApiKey));
    let model = focus_order::editable(model, editable.then_some(Message::Model));
    let name = focus_order::editable(name, editable.then_some(|value| Message::Models(Action::Name(value))));
    section = section
        .push(name)
        .push(key)
        .push(model)
        .push(text(tr("Saved privately for this endpoint. Changing the endpoint never forwards this key to another host.")).size(12).color(p.muted))
        .push(row![
            button(text(tr("Discover models")).size(12)).on_press_maybe(connection_testable(app.running, app.models.loading).then_some(Message::Models(Action::Refresh))).padding([7, 10]).style(button::secondary),
            button(text(tr("Choose model")).size(12)).on_press_maybe(editable.then_some(Message::Models(Action::Open))).padding([7, 10]).style(button::secondary),
            Space::new().width(Fill),
            button(text(tr("Save")).size(13)).on_press_maybe(editable.then_some(Message::Models(Action::ApplyProvider(false)))).padding([7, 14]),
        ].spacing(8));
    container(section)
        .padding([12, 14])
        .width(Fill)
        .style(move |_| api_key_editor_style(app.dark))
        .into()
}

fn api_keys(app: &Mercury) -> Element<'_, Message> {
    use super::models::{Action, Preset};
    let p=ui::palette(app.dark);
    let mut content=column![section_heading("key",tr("API keys"),app.dark)].spacing(12);
    let plugins = mercury_engine::model_provider::registered();
    let has_claude_api = plugins.iter().any(|id| id.as_str() == "claude-api");
    for preset in [Preset::OpenRouter,Preset::OpenAi,Preset::Anthropic,Preset::GoogleAiStudio,Preset::MartLlm,Preset::HaryAi,Preset::OpenCodeGo,Preset::CommandCode]
        .into_iter().filter(|preset| *preset != Preset::Anthropic || !has_claude_api)
        .chain(plugins.into_iter().map(Preset::Plugin))
    {
        content=content.push(button(row![text(tr(preset.name())).size(14).font(semibold()),Space::new().width(Fill),icon("chevron",16.0,p.muted)].spacing(10)).on_press_maybe((!app.running).then_some(Message::Models(Action::Preset(preset)))).padding([10,12]).width(Fill).style(button::text));
    }
    if app.is_portal() {
        content=content.push(super::models::endpoint_rows(app));
    } else {
        content=content
            .push(super::models::unselected_endpoint_rows(app))
            .push(Space::new().height(4))
            .push(api_key_editor(app));
    }
    if let Some(error)=&app.models.error {content=content.push(text(error).size(12).color(p.muted));}
    if app.models.loading {content=content.push(text(tr("Loading models…")).size(12).color(p.muted));}
    settings_content(content.into())
}

/// What is specific to a vendor's endpoint, shown beside the form only while that vendor's
/// endpoint is the one being edited. A plain custom endpoint has no such note.
fn endpoint_note(kind: mercury_engine::ProviderKind) -> Option<&'static str> {
    if kind == mercury_engine::ProviderKind::CliProxyApi {
        Some(tr("Enter the proxy URL and its client API key, then discover its models."))
    } else if kind == mercury_engine::ProviderKind::OpenCodeGo {
        Some(tr("OpenCode Go uses Bearer auth and a stable session header. Paste your key, then discover models."))
    } else if kind.is_commandcode() {
        Some(tr("Paste your Command Code API key, then discover models. Zero Data Retention is on by default; billing is in Command Code Studio."))
    } else {
        None
    }
}

/// Whether an endpoint at this address is normally used without a key: a server on this computer
/// or on the local network. A vendor's endpoint and any other host expect one.
fn key_is_optional(config: &mercury_engine::Config) -> bool {
    use url::Host;
    if config.kind != mercury_engine::ProviderKind::Auto {
        return false;
    }
    let Ok(address) = url::Url::parse(config.base_url.trim()) else { return false };
    match address.host() {
        // A name without a dot, `localhost` included, is a machine on this network.
        Some(Host::Domain(name)) => name.ends_with(".localhost") || name.ends_with(".local") || !name.contains('.'),
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        None => false,
    }
}

/// What to type as the address. A vendor's endpoint comes with its own.
fn address_hint(kind: mercury_engine::ProviderKind) -> Option<&'static str> {
    (kind == mercury_engine::ProviderKind::Auto)
        .then(|| tr("The address the API is served from. Most servers expect it to end in /v1."))
}

/// The warning under an empty key for a plain endpoint that is not a local server.
fn missing_key_hint(config: &mercury_engine::Config) -> Option<&'static str> {
    (config.kind == mercury_engine::ProviderKind::Auto && !key_is_optional(config) && config.api_key.trim().is_empty())
        .then(|| tr("Hosted endpoints reject requests without a key. Leave this empty only if your server accepts them."))
}

/// What testing the address in the form found, once it has answered.
fn connection_result(listed: Option<usize>) -> Option<String> {
    Some(match listed? {
        0 => tr("Connected, but this endpoint lists no models. Type the model ID it serves.").to_owned(),
        count => crate::tr_format!(
            "Connected. This endpoint lists {} models: choose one, then save.",
            "已连接。此端点列出了 {} 个模型：请选择一个，然后保存。",
            "已連線。此端點列出了 {} 個模型：請選擇一個，然後儲存。",
            count
        ),
    })
}

/// The form and its buttons hold still while a turn is running.
fn endpoint_inputs_editable(running: bool) -> bool { !running }

/// One connection test at a time, and none while a turn is running.
fn connection_testable(running: bool, loading: bool) -> bool { !running && !loading }

fn endpoints(app: &Mercury) -> Element<'_, Message> {
    use super::models::{Action,Preset};
    let p=ui::palette(app.dark);
    let optional_key=key_is_optional(&app.config);
    let endpoint=text_input("https://example.com/v1",&app.config.base_url).id(PROVIDER_BASE_URL_INPUT).padding(9).size(13);
    let model=text_input(tr("Model ID, or choose one after testing"),&app.config.model).id(PROVIDER_MODEL_INPUT).padding(9).size(13);
    let key=text_input(if optional_key {tr("API key (optional for a local server)")} else {tr("API key")},&app.config.api_key).id(PROVIDER_API_KEY_INPUT).secure(true).padding(9).size(13);
    let name=text_input(tr("Endpoint name"),&app.models.endpoint_name).id(PROVIDER_ENDPOINT_NAME_INPUT).padding(9).size(13);
    let editable=endpoint_inputs_editable(app.running);
    let endpoint=focus_order::editable(endpoint,editable.then_some(Message::BaseUrl));
    let model=focus_order::editable(model,editable.then_some(Message::Model));
    let key=focus_order::editable(key,editable.then_some(Message::ApiKey));
    let name=focus_order::editable(name,editable.then_some(|value|Message::Models(Action::Name(value))));
    let preset=|preset:Preset,label:&'static str| button(text(label).size(12)).on_press_maybe(editable.then_some(Message::Models(Action::Preset(preset)))).padding([6,10]).style(button::secondary);
    let mut content=column![section_heading("globe",tr("Custom endpoints"),app.dark),
        text(tr("Connect Mercury to an OpenAI-compatible server, a native Anthropic Messages endpoint or a CLIProxyAPI proxy. Choose a saved endpoint to edit it, or add one.")).size(12).color(p.muted),
        super::models::endpoint_rows(app),
        text(tr("Add an endpoint")).size(12),
        row![
            preset(Preset::Custom,tr("Empty form")),
            preset(Preset::Ollama,Preset::Ollama.name()),
            preset(Preset::LmStudio,Preset::LmStudio.name()),
            preset(Preset::LlamaCpp,Preset::LlamaCpp.name()),
            preset(Preset::Vllm,Preset::Vllm.name()),
            preset(Preset::CliProxyApi,Preset::CliProxyApi.name()),
        ].spacing(8).wrap(),
        Space::new().height(8),
        text(if app.models.selected_endpoint.is_some() {tr("Edit endpoint")} else {tr("New endpoint")}).size(14).font(semibold()),
    ].spacing(12);
    if let Some(note)=endpoint_note(app.config.kind) {content=content.push(text(note).size(12).color(p.muted));}
    content=content.push(text(tr("Name")).size(12)).push(name).push(text(tr("Base URL")).size(12)).push(endpoint);
    if let Some(hint)=address_hint(app.config.kind) {content=content.push(text(hint).size(12).color(p.muted));}
    content=content.push(text(tr("API key")).size(12)).push(key);
    if let Some(hint)=missing_key_hint(&app.config) {content=content.push(text(hint).size(12).color(p.muted));}
    content=content.push(text(tr("Model")).size(12)).push(model)
        .push(row![button(text(tr("Test connection")).size(12)).on_press_maybe(connection_testable(app.running,app.models.loading).then_some(Message::Models(Action::Refresh))).padding([7,10]).style(button::secondary),
            button(text(tr("Choose model")).size(12)).on_press_maybe(editable.then_some(Message::Models(Action::Open))).padding([7,10]).style(button::secondary),Space::new().width(Fill),
            button(text(tr("Save")).size(13)).on_press_maybe(editable.then_some(Message::Models(Action::SaveEndpoint))).padding([7,14])].spacing(8));
    if app.models.loading {
        content=content.push(text(tr("Testing the connection…")).size(12).color(p.muted));
    } else if let Some(error)=&app.models.error {
        content=content.push(text(error).size(12).color(p.muted));
    } else if let Some(result)=connection_result(app.models.listed_models(&app.config)) {
        content=content.push(text(result).size(12).color(p.muted));
    }
    if app.config.kind == mercury_engine::ProviderKind::CliProxyApi {
        content = content.push(super::models::cliproxyapi::view(app));
    }
    settings_content(content.into())
}

/// SettingsCard: the card role (2% fill, 5% hairline, r4) holding 64px rows on a
/// 16px inset, divided by 3% lines.
pub(super) fn card<'a>(rows: Vec<Element<'a, Message>>, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let mut body = column![];
    for (index, row_element) in rows.into_iter().enumerate() {
        if index > 0 { body = body.push(container(Space::new().height(1).width(Fill)).style(move |_| container::Style { background: Some(p.ink(0.03).into()), ..Default::default() })); }
        body = body.push(row_element);
    }
    container(body).width(Fill).style(move |_| container::Style {
        background: Some(p.ink(0.02).into()),
        border: Border { color: p.ink(0.05), width: 1.0, radius: 4.0.into() }, ..Default::default() }).into()
}
/// One settings row: 14px Medium title, 14px tertiary description, the control at the end.
pub(super) fn card_row<'a>(title: &'a str, description: &'a str, control: Element<'a, Message>, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let mut label = column![text(title).size(14).font(medium())].spacing(2).width(Fill);
    if !description.is_empty() { label = label.push(text(description).size(13).color(p.ink(0.6)).line_height(1.4)); }
    container(row![label, control].spacing(24).align_y(Alignment::Center)).padding([12, 16]).width(Fill).height(Length::Shrink)
        .style(|_| container::Style::default()).into()
}
/// `card_row` for a control too wide to share a line with its description: the controls
/// go on their own line below, aligned to the right edge like a single control would be.
pub(super) fn card_row_stacked<'a>(title: &'a str, description: &'a str, control: Element<'a, Message>, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let mut label = column![text(title).size(14).font(medium())].spacing(2).width(Fill);
    if !description.is_empty() { label = label.push(text(description).size(13).color(p.ink(0.6)).line_height(1.4)); }
    container(column![label, row![Space::new().width(Fill), control]].spacing(10)).padding([12, 16]).width(Fill).into()
}
/// `card_row` for titles built at runtime (saved connection names and details).
pub(super) fn card_row_owned<'a>(title: String, description: String, control: Element<'a, Message>, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let mut label = column![text(title).size(14).font(medium())].spacing(2).width(Fill);
    if !description.is_empty() { label = label.push(text(description).size(13).color(p.ink(0.6))); }
    container(row![label, control].spacing(24).align_y(Alignment::Center)).padding([12, 16]).width(Fill).into()
}
/// Section head above a card: 14px at .8 ink.
pub(super) fn section_title<'a>(title: &'a str, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    container(text(title).size(14).font(medium()).color(p.ink(0.8))).padding(Padding { bottom: 4.0, ..Padding::ZERO }).into()
}
/// Portal switch: the brand fill when on.
pub(super) fn switch<'a>(on: bool, message: impl Fn(bool) -> Message + 'a, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    iced::widget::toggler(on).on_toggle(message).size(18).style(move |theme, status| {
        let mut style = iced::widget::toggler::default(theme, status);
        let toggled = matches!(status, iced::widget::toggler::Status::Active { is_toggled: true } | iced::widget::toggler::Status::Hovered { is_toggled: true });
        style.background = if toggled || on { super::shell_art::accent().fill().into() } else { p.ink(0.12).into() };
        style.foreground = if toggled || on { super::shell_art::accent().on().into() } else { Color::WHITE.into() };
        style
    }).into()
}
/// Portal text field: a faint fill, hairline border, r3.
pub(super) fn field_style(dark: bool) -> impl Fn(&iced::Theme, text_input::Status) -> text_input::Style {
    let p = ui::palette(dark);
    move |theme, status| {
        let mut style = text_input::default(theme, status);
        style.background = p.ink(0.04).into();
        style.border = Border { color: if matches!(status, text_input::Status::Focused { .. }) { p.accent } else { p.ink(0.1) }, width: 1.0, radius: 3.0.into() };
        style.value = p.foreground; style.placeholder = p.ink(0.4);
        style
    }
}
fn medium() -> Font { Font { weight: iced::font::Weight::Medium, ..super::appearance::font() } }
pub(super) fn settings_content(content: Element<'_, Message>) -> Element<'_, Message> {
    quiet_scroll(
        container(content)
            .padding(Padding {
                top: 4.0,
                right: 32.0,
                bottom: 80.0,
                left: 32.0,
            })
            .width(Fill),
    )
    .height(Fill)
    .into()
}

fn section_heading<'a>(name: &'static str, title: &'a str, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    row![
        icon(name, 16.0, p.muted),
        text(title).size(14).font(semibold())
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn nav_item<'a>(
    name: &'static str,
    title: &'a str,
    active: bool,
    nested: bool,
    message: Message,
    dark: bool,
) -> Element<'a, Message> {
    let p = ui::palette(dark);
    // Top-level rows read at full ink with icons at .4; nested sub-pages stay quieter.
    let glyph = p.ink(if active { 1.0 } else { 0.4 });
    let label = if nested && !active { p.muted } else { p.foreground };
    button(
        // A fixed-height button keeps its content at the top: center the row in it.
        container(row![icon(name, if nested { 14.0 } else { 16.0 }, glyph), text(title).size(if nested { 13 } else { 14 }).font(semibold()).color(label)]
            .spacing(12).align_y(Alignment::Center)).height(Fill).center_y(Fill),
    )
    .on_press(message)
    .height(if nested { 34 } else { 40 })
    .width(Fill)
    .padding([0, if nested { 24 } else { 12 }])
    .style(move |_, status| button::Style {
        background: if active { Some(p.ink(0.05).into()) }
            else if status == button::Status::Hovered { Some(p.ink(0.03).into()) } else { None },
        text_color: label,
        border: Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    })
    .into()
}


pub(super) fn semibold() -> Font {
    Font {
        weight: iced::font::Weight::Semibold,
        ..crate::appearance::font()
    }
}

// Original Tabler outline paths, as used by the official icons.ts aliases.
pub(super) fn icon(name: &str, size: f32, color: Color) -> Element<'static, Message> {
    if name == "account" {
        // Original codicon-account from the bundled source font (U+EB99).
        return text("\u{eb99}")
            .font(Font::with_name("codicon"))
            .size(size)
            .color(color)
            .into();
    }
    let body = match name {
        "palette"=>"<path d='M12 21a9 9 0 0 1 0 -18c4.97 0 9 3.582 9 8c0 1.06 -.474 2.078 -1.318 2.828c-.844 .75 -1.989 1.172 -3.182 1.172h-2.5a2 2 0 0 0 -1 3.75a1.3 1.3 0 0 1 -1 2.25'/><path d='M7.5 10.5a1 1 0 1 0 2 0a1 1 0 1 0 -2 0'/><path d='M11.5 7.5a1 1 0 1 0 2 0a1 1 0 1 0 -2 0'/><path d='M15.5 10.5a1 1 0 1 0 2 0a1 1 0 1 0 -2 0'/>",
        "folder"=>"<path d='M5 4h4l3 3h7a2 2 0 0 1 2 2v8a2 2 0 0 1 -2 2h-14a2 2 0 0 1 -2 -2v-11a2 2 0 0 1 2 -2'/>",
        "comment"=>"<path d='M3 20l1.3 -3.9c-2.324 -3.437 -1.426 -7.872 2.1 -10.374c3.526 -2.501 8.59 -2.296 11.845 .48c3.255 2.777 3.695 7.266 1.029 10.501c-2.666 3.235 -7.615 4.215 -11.574 2.293l-4.7 1'/>",
        "mic"=>"<path d='M9 5a3 3 0 0 1 3 -3a3 3 0 0 1 3 3v5a3 3 0 0 1 -3 3a3 3 0 0 1 -3 -3l0 -5'/><path d='M5 10a7 7 0 0 0 14 0'/><path d='M8 21l8 0'/><path d='M12 17l0 4'/>",
        "shield"=>"<path d='M5 13a2 2 0 0 1 2 -2h10a2 2 0 0 1 2 2v6a2 2 0 0 1 -2 2h-10a2 2 0 0 1 -2 -2v-6'/><path d='M11 16a1 1 0 1 0 2 0a1 1 0 0 0 -2 0'/><path d='M8 11v-4a4 4 0 1 1 8 0v4'/>",
        "brain"=>"<path d='M15.5 13a3.5 3.5 0 0 0 -3.5 3.5v1a3.5 3.5 0 0 0 7 0v-1.8'/><path d='M8.5 13a3.5 3.5 0 0 1 3.5 3.5v1a3.5 3.5 0 0 1 -7 0v-1.8'/><path d='M17.5 16a3.5 3.5 0 0 0 0 -7h-.5'/><path d='M19 9.3v-2.8a3.5 3.5 0 0 0 -7 0'/><path d='M6.5 16a3.5 3.5 0 0 1 0 -7h.5'/><path d='M5 9.3v-2.8a3.5 3.5 0 0 1 7 0v10'/>",
        "settings"=>"<path d='M7 10h3v-3l-3.5 -3.5a6 6 0 0 1 8 8l6 6a2 2 0 0 1 -3 3l-6 -6a6 6 0 0 1 -8 -8l3.5 3.5'/>",
        "keyboard"=>"<path d='M2 8a2 2 0 0 1 2 -2h16a2 2 0 0 1 2 2v8a2 2 0 0 1 -2 2h-16a2 2 0 0 1 -2 -2l0 -8'/><path d='M6 10l0 .01'/><path d='M10 10l0 .01'/><path d='M14 10l0 .01'/><path d='M18 10l0 .01'/><path d='M6 14l0 .01'/><path d='M18 14l0 .01'/><path d='M10 14l4 .01'/>",
        "bell"=>"<path d='M10 5a2 2 0 1 1 4 0a7 7 0 0 1 4 6v3a4 4 0 0 0 2 3h-16a4 4 0 0 0 2 -3v-3a7 7 0 0 1 4 -6'/><path d='M9 17v1a3 3 0 0 0 6 0v-1'/>",
        "cpu" => {
            "<path d='M5 6a1 1 0 0 1 1 -1h12a1 1 0 0 1 1 1v12a1 1 0 0 1 -1 1h-12a1 1 0 0 1 -1 -1l0 -12'/><path d='M9 9h6v6h-6l0 -6M3 10h2M3 14h2M10 3v2M14 3v2M21 10h-2M21 14h-2M14 21v-2M10 21v-2'/>"
        }
        "bolt" => "<path d='M13 3l0 7l6 0l-8 11l0 -7l-6 0l8 -11'/>",
        "key" => {
            "<path d='M16.555 3.843l3.602 3.602a2.877 2.877 0 0 1 0 4.069l-2.643 2.643a2.877 2.877 0 0 1 -4.069 0l-.301 -.301l-6.558 6.558a2 2 0 0 1 -1.239 .578l-.175 .008h-1.172a1 1 0 0 1 -.993 -.883l-.007 -.117v-1.172a2 2 0 0 1 .467 -1.284l.119 -.13l.414 -.414h2v-2h2v-2l2.144 -2.144l-.301 -.301a2.877 2.877 0 0 1 0 -4.069l2.643 -2.643a2.877 2.877 0 0 1 4.069 0'/><path d='M15 9h.01'/>"
        }
        "globe" => {
            "<path d='M7 9a4 4 0 1 0 8 0a4 4 0 0 0 -8 0M5.75 15a8.015 8.015 0 1 0 9.25 -13M11 17v4M7 21h8'/>"
        }
        "archive" => {
            "<path d='M3 6a2 2 0 0 1 2 -2h14a2 2 0 0 1 2 2a2 2 0 0 1 -2 2h-14a2 2 0 0 1 -2 -2M5 8v10a2 2 0 0 0 2 2h10a2 2 0 0 0 2 -2v-10M10 12l4 0'/>"
        }
        "search" => "<path d='M3 10a7 7 0 1 0 14 0a7 7 0 1 0 -14 0M21 21l-6 -6'/>",
        "x" => "<path d='M18 6l-12 12M6 6l12 12'/>",
        "chevron" => "<path d='M9 6l6 6l-6 6'/>",
        "refresh" => "<path d='M20 11a8.1 8.1 0 0 0 -15.5 -2m-.5 -4v4h4'/><path d='M4 13a8.1 8.1 0 0 0 15.5 2m.5 4v-4h-4'/>",
        "copy" => "<path d='M7 9.667a2.667 2.667 0 0 1 2.667 -2.667h8.666a2.667 2.667 0 0 1 2.667 2.667v8.666a2.667 2.667 0 0 1 -2.667 2.667h-8.666a2.667 2.667 0 0 1 -2.667 -2.667z'/><path d='M4.012 16.737a2 2 0 0 1 -1.012 -1.737v-10c0 -1.1 .9 -2 2 -2h10c.75 0 1.158 .385 1.5 1'/>",
        "chevron-down" => "<path d='M6 9l6 6l6 -6'/>",
        _ => "<path d='M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0M12 9h.01M11 12h1v4h1'/>",
    };
    let stroke = format!(
        "#{:02x}{:02x}{:02x}",
        (color.r * 255.0) as u8,
        (color.g * 255.0) as u8,
        (color.b * 255.0) as u8
    );
    let bytes = format!("<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24' fill='none' stroke='{stroke}' stroke-width='2' stroke-linecap='round' stroke-linejoin='round'>{body}</svg>").into_bytes();
    svg(ui::cached_svg(String::from_utf8(bytes).unwrap_or_default()))
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .into()
}

/// Port of about-settings.tsx: VersionHero (BrandMark, app name, version ·
/// channel), the Updates section, and the VersionDetails card.
fn about(app:&Mercury)->Element<'_,Message>{
    let p=ui::palette(app.dark);
    let revision=super::statusbar::source_revision();
    let version=crate::updates::current();
    let brand=iced::widget::image(ui::static_image(include_bytes!("../../../assets/icon.png").as_slice()))
        .width(Length::Fixed(64.0)).height(Length::Fixed(64.0));
    let hero=column![brand,
        column![text("Mercury").size(18).font(ui::medium()),text(crate::tr_format!("Version {version} · Native (Rust)", "版本 {version} · 原生（Rust）", "版本 {version} · 原生（Rust）")).size(12).color(p.muted)].spacing(4).align_x(Alignment::Center)]
        .spacing(12).align_x(Alignment::Center).width(Fill).padding(Padding{top:24.0,bottom:8.0,..Padding::ZERO});
    let card=|content:Element<'static,Message>|container(content).padding([12,12]).width(Fill)
        // The card surface every other settings page uses, so text and links keep their contrast.
        .style(move|_|container::Style{background:Some(p.card.into()),border:Border{radius:8.0.into(),width:1.0,color:p.border},..Default::default()});
    let heading=|label:&'static str,glyph:&'static str|row![icon(glyph,16.0,p.muted),text(label).size(14).font(ui::medium())].spacing(8).align_y(Alignment::Center);
    let state=&app.updates;
    let act=|action|Message::Updates(action);
    let mut buttons=row![].spacing(8);
    if state.update.is_some()&&state.saved.is_none() {buttons=buttons.push(button(text(tr("Download update")).size(12)).padding([5,10]).on_press_maybe((!state.busy).then(||act(super::updates::Action::Download))));}
    if state.saved.is_some() {buttons=buttons.push(button(text(if cfg!(target_os="linux") {tr("Show in folder")} else {tr("Quit and install")}).size(12)).padding([5,10]).on_press_maybe((!state.busy).then(||act(super::updates::Action::Install))));}
    buttons=buttons.push(button(text(if state.busy {tr("Working…")} else {tr("Check for updates")}).size(12)).padding([5,10]).style(ui::quiet_button).on_press_maybe((!state.busy).then(||act(super::updates::Action::Check))))
        .push(button(text(tr("Release notes")).size(12)).padding([5,10]).style(ui::quiet_button).on_press(Message::Link(super::updates::RELEASES.into())));
    let updates=card(column![
        row![text(state.note.clone().unwrap_or_else(||tr("Check GitHub for a newer Mercury release.").into())).size(13).width(Fill),buttons].spacing(12).align_y(Alignment::Center),
        iced::widget::checkbox(state.at_startup).label(tr("Check when Mercury starts")).on_toggle(move|on|act(super::updates::Action::AtStartup(on))).size(14).text_size(12),
    ].spacing(10).into());
    let row_item=|label:&'static str,value:Element<'static,Message>|row![text(label).size(13).color(p.muted),Space::new().width(Fill),value].spacing(16).align_y(Alignment::Center);
    let plain=|value:String|->Element<'static,Message>{text(value).size(13).into()};
    let commit:Element<'static,Message>=if let Some(revision)=revision {
        let repo=super::updates::RELEASES.trim_end_matches("/releases");
        button(text(revision[..revision.len().min(14)].to_owned()).size(12).font(iced::Font::MONOSPACE).color(p.accent))
            .padding(0).style(ui::quiet_button).on_press(Message::Link(format!("{repo}/commit/{revision}"))).into()
    } else { plain(tr("Unavailable").into()) };
    let revision=revision.unwrap_or(tr("Unavailable"));
    let mut details=column![
        row_item(tr("Version"),plain(format!("v{version}"))),
        row_item(tr("Commit"),commit),
        row_item(tr("Distribution"),plain(if cfg!(target_os="macos"){tr("Desktop app (macOS)").into()}else{tr("Desktop app").into()})),
        row_item(tr("Runtime"),plain(tr("Embedded runtime (Rust)").into())),
        row_item(tr("Platform"),plain(format!("{} · {}",std::env::consts::OS,std::env::consts::ARCH))),
    ].spacing(8);
    let mut copy=format!("Mercury v{version} (native Rust)\nCommit {revision}\n{} / {}",std::env::consts::OS,std::env::consts::ARCH);
    if let Some(library)=&app.library{
        let folder=library.root().display().to_string();
        copy.push_str(&format!("\nData {folder}"));
        details=details.push(row_item(tr("Data folder"),text(folder).size(12).color(p.muted).into()));
    }
    let body=column![
        hero,
        column![
            heading(tr("Updates"),"refresh"),updates,
            heading(tr("Machines"),"cpu"),card(super::machine_versions::view(app)),
            row![heading(tr("Version details"),"info"),Space::new().width(Fill),
                button(row![icon("copy",13.0,p.muted),text(tr("Copy")).size(12)].spacing(5).align_y(Alignment::Center)).padding([4,8]).style(ui::quiet_button).on_press(Message::Copy(copy))].align_y(Alignment::Center),
            card(details.into()),
            heading(tr("Usage stats"),"graph-line"),
            card(row![column![text(tr("Share usage stats")).size(13).font(ui::medium()),
                text(tr("Once a day: a random ID, your OS, the app version and that Mercury was used. Never chats or files.")).size(12).color(p.muted)].spacing(3).width(Fill),
                switch(app.usage_stats.sharing(),|on|Message::UsageStats(super::usage_stats::Action::Toggle(on)),app.dark)].spacing(12).align_y(Alignment::Center).into()),
        ].spacing(12).max_width(672),
    ].spacing(16).align_x(Alignment::Center).width(Fill);
    settings_content(body.into())
}

/// The redesign's thin scrollbar: a 3px faint thumb and no track.
pub(super) fn quiet_scroll<'a>(content: impl Into<Element<'a, Message>>) -> scrollable::Scrollable<'a, Message> {
    scrollable(content).direction(scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(3).scroller_width(3).margin(2)))
        .style(|theme: &iced::Theme, status| { let mut style = scrollable::default(theme, status);
            style.vertical_rail.scroller.background = Color { a: 0.14, ..theme.palette().text }.into(); style.vertical_rail.background = None; style })
}

#[cfg(test)]
mod endpoint_text_tests {
    use super::*;

    #[test]
    fn endpoint_inputs_are_editable_only_when_no_turn_is_running() {
        assert!(endpoint_inputs_editable(false));
        assert!(!endpoint_inputs_editable(true));
        for (running, loading, testable) in [(false, false, true), (true, false, false), (false, true, false), (true, true, false)] {
            assert_eq!(connection_testable(running, loading), testable, "running {running}, loading {loading}");
        }
    }

    #[test]
    fn only_a_vendors_endpoint_carries_that_vendors_note() {
        use mercury_engine::ProviderKind;
        assert_eq!(endpoint_note(ProviderKind::CliProxyApi), Some("Enter the proxy URL and its client API key, then discover its models."));
        assert!(endpoint_note(ProviderKind::OpenCodeGo).unwrap().contains("Bearer auth"));
        assert!(endpoint_note(ProviderKind::CommandCode).unwrap().contains("Zero Data Retention"));
        assert_eq!(endpoint_note(ProviderKind::Auto), None, "a custom endpoint is not described as a vendor's");
    }

    #[test]
    fn a_key_is_optional_only_for_a_plain_endpoint_on_this_computer_or_network() {
        use mercury_engine::{Config, ProviderKind};
        let at = |kind, base: &str| Config { kind, base_url: base.into(), ..Default::default() };
        for local in ["http://localhost:11434/v1", "http://127.0.0.1:8317/", "http://[::1]:8080/v1", "http://192.168.1.20:8000/v1", "http://10.0.0.5/v1", "http://workstation:1234/v1", "http://nas.local/v1", " http://localhost:1234/v1 ", "http://app.localhost/v1", "http://169.254.10.2/v1", "http://[fd00::1]:8080/v1", "http://[fe80::1]:8080/v1"] {
            assert!(key_is_optional(&at(ProviderKind::Auto, local)), "{local}");
        }
        for hosted in ["https://api.deepseek.com/v1", "https://llm.example.com/v1", "http://8.8.8.8/v1", "http://[2001:4860:4860::8888]/v1", "", "not a url", "localhost:11434"] {
            assert!(!key_is_optional(&at(ProviderKind::Auto, hosted)), "{hosted}");
        }
        // A vendor's route decides for itself, wherever it is served from.
        for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo, ProviderKind::CommandCode] {
            assert!(!key_is_optional(&at(kind, "http://127.0.0.1:8317/")), "{kind:?}");
        }
    }

    #[test]
    fn the_form_explains_the_address_and_a_missing_key_only_for_a_plain_endpoint() {
        use mercury_engine::{Config, ProviderKind};
        assert!(address_hint(ProviderKind::Auto).unwrap().contains("/v1"));
        let at = |kind, base: &str, key: &str| Config { kind, base_url: base.into(), api_key: key.into(), ..Default::default() };
        let hosted = "https://llm.example.com/v1";
        assert!(missing_key_hint(&at(ProviderKind::Auto, hosted, "")).unwrap().contains("reject requests without a key"));
        assert!(missing_key_hint(&at(ProviderKind::Auto, hosted, "  ")).is_some(), "spaces are not a key");
        assert_eq!(missing_key_hint(&at(ProviderKind::Auto, hosted, "sk-fixture")), None);
        assert_eq!(missing_key_hint(&at(ProviderKind::Auto, "http://localhost:11434/v1", "")), None, "a local server needs none");
        for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo, ProviderKind::CommandCode] {
            assert_eq!(address_hint(kind), None, "{kind:?}");
            assert_eq!(missing_key_hint(&at(kind, hosted, "")), None, "{kind:?}");
        }
    }

    #[test]
    fn a_tested_connection_says_what_the_endpoint_listed() {
        assert_eq!(connection_result(None), None, "nothing is claimed before the address answers");
        assert!(connection_result(Some(0)).unwrap().contains("lists no models"));
        assert_eq!(connection_result(Some(12)).unwrap(), "Connected. This endpoint lists 12 models: choose one, then save.");
    }

    fn sample_api_key_app() -> Mercury {
        use mercury_engine::{ProviderKind, credentials::EndpointProfile};
        let (mut app, _) = Mercury::new();
        app.portal_connected = false;
        app.config.kind = ProviderKind::Auto;
        app.config.base_url = "https://api.example.com/v1".into();
        app.config.api_key = "sk-fixture".into();
        app.config.model = "gemini-2.5-pro".into();
        app.models.endpoint_name = "Studio primary".into();
        app.models.selected_endpoint = Some("custom-1".into());
        app.models.endpoints = vec![
            EndpointProfile {
                id: "custom-1".into(),
                name: "Studio primary".into(),
                base_url: "https://api.example.com/v1".into(),
                model: "gemini-2.5-pro".into(),
                has_key: true,
                kind: ProviderKind::Auto,
                protocol: None,
                native: None,
            },
            EndpointProfile {
                id: "proxy-1".into(),
                name: "CLIProxyAPI local".into(),
                base_url: "http://127.0.0.1:8317/".into(),
                model: String::new(),
                has_key: false,
                kind: ProviderKind::CliProxyApi,
                protocol: None,
                native: None,
            },
        ];
        app
    }

    fn key_x_event() -> iced::Event {
        use iced::keyboard::{self, Key, Modifiers, key::{Code, Physical}};
        let key = Key::Character("x".into());
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: Physical::Code(Code::KeyX),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: Some("x".into()),
            repeat: false,
        })
    }

    fn type_in_editor_input(app: &Mercury, id: &'static str) -> Vec<Message> {
        use iced::advanced::{clipboard, mouse, renderer::Headless, widget::operation::focusable};
        use iced_runtime::{UserInterface, user_interface::Cache};
        let mut renderer = iced::futures::executor::block_on(
            <iced::Renderer as Headless>::new(crate::appearance::UI_FONT, 16.into(), Some("tiny-skia")),
        )
        .unwrap();
        let mut ui = UserInterface::build(
            api_key_editor(app),
            iced::Size::new(600.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(id)));
        let mut messages = Vec::new();
        let _ = ui.update(
            &[key_x_event()],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    }

    #[test]
    fn registering_claude_replaces_only_the_anthropic_preset() {
        use crate::interaction_tests::{element_texts, isolated_ui_test};
        isolated_ui_test(|| {
            mercury_gateway::register_model_providers().unwrap();
            let app = sample_api_key_app();
            let labels = element_texts(api_keys(&app));
            assert!(labels.iter().any(|label| label == "OpenRouter"));
            assert!(!labels.iter().any(|label| label == "Anthropic"));
            assert_eq!(labels.iter().filter(|label| *label == "Claude API (paid)").count(), 1);
        });
    }

    #[test]
    fn api_keys_keeps_selected_endpoint_adjacent_to_its_editor_after_unselected_rows() {
        use super::super::models::{Action, selected_endpoint_profile};
        use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};
        isolated_ui_test(|| {
            let mut app = sample_api_key_app();
            assert_eq!(
                selected_endpoint_profile(&app).map(|e| e.id.as_str()),
                Some("custom-1")
            );
            let labels = element_texts(api_keys(&app));
            let proxy = labels.iter().position(|s| s == "CLIProxyAPI local").expect("unselected row");
            let selected = labels.iter().position(|s| s == "Studio primary").expect("selected row");
            let selected_url = labels.iter().position(|s| s == "https://api.example.com/v1").expect("selected row url");
            let in_use = labels.iter().position(|s| s == "In use").expect("selected row status");
            let discover = labels.iter().position(|s| s == "Discover models").expect("editor controls");
            assert!(proxy < selected, "unselected endpoints should appear above the selected config section: {labels:?}");
            assert!(selected < selected_url && selected_url < in_use && in_use < discover, "selected endpoint row should appear immediately with its editor: {labels:?}");
            assert_eq!(labels.iter().filter(|s| s.as_str() == "Studio primary").count(), 1, "selected endpoint should not be duplicated: {labels:?}");
            assert_eq!(labels.iter().filter(|s| s.as_str() == "Remove").count(), 2, "both unselected and selected rows keep Remove: {labels:?}");

            assert!(matches!(
                click_label(api_key_editor(&app), "Studio primary").as_slice(),
                [Message::Models(Action::UseEndpoint(id))] if id == "custom-1"
            ));
            assert!(matches!(
                click_label(api_key_editor(&app), "Remove").as_slice(),
                [Message::Models(Action::RemoveEndpoint(id))] if id == "custom-1"
            ));
            app.running = true;
            assert!(click_label(api_key_editor(&app), "Studio primary").is_empty());
            assert!(click_label(api_key_editor(&app), "Remove").is_empty());
        });
    }

    #[test]
    fn api_key_editor_inputs_and_actions_respect_running_and_loading_guards() {
        use super::super::models::Action;
        use crate::interaction_tests::{click_label, isolated_ui_test};
        isolated_ui_test(|| {
            let mut app = sample_api_key_app();
            assert!(matches!(
                type_in_editor_input(&app, PROVIDER_ENDPOINT_NAME_INPUT).as_slice(),
                [Message::Models(Action::Name(v))] if v.contains('x')
            ));
            assert!(matches!(
                type_in_editor_input(&app, PROVIDER_API_KEY_INPUT).as_slice(),
                [Message::ApiKey(v)] if v.contains('x')
            ));
            assert!(matches!(
                type_in_editor_input(&app, PROVIDER_MODEL_INPUT).as_slice(),
                [Message::Model(v)] if v.contains('x')
            ));
            assert!(matches!(
                click_label(api_key_editor(&app), "Discover models").as_slice(),
                [Message::Models(Action::Refresh)]
            ));
            assert!(matches!(
                click_label(api_key_editor(&app), "Choose model").as_slice(),
                [Message::Models(Action::Open)]
            ));
            assert!(matches!(
                click_label(api_key_editor(&app), "Save").as_slice(),
                [Message::Models(Action::ApplyProvider(false))]
            ));

            app.models.loading = true;
            assert!(click_label(api_key_editor(&app), "Discover models").is_empty());
            app.models.loading = false;

            app.running = true;
            assert!(type_in_editor_input(&app, PROVIDER_ENDPOINT_NAME_INPUT).is_empty());
            assert!(type_in_editor_input(&app, PROVIDER_API_KEY_INPUT).is_empty());
            assert!(type_in_editor_input(&app, PROVIDER_MODEL_INPUT).is_empty());
            assert!(click_label(api_key_editor(&app), "Discover models").is_empty());
            assert!(click_label(api_key_editor(&app), "Choose model").is_empty());
            assert!(click_label(api_key_editor(&app), "Save").is_empty());
        });
    }

    #[test]
    fn api_key_editor_renders_grouped_background_and_border() {
        use crate::interaction_tests::isolated_ui_test;
        use iced_core::renderer::Headless;
        isolated_ui_test(|| {
            for dark in [false, true] {
                let p = ui::palette(dark);
                let style = api_key_editor_style(dark);
                assert_eq!(style.background, Some(p.ink(0.02).into()));
                assert_eq!(style.border.color, p.ink(0.08));
                assert_eq!(style.border.width, 1.0);
                assert_eq!(style.border.radius, iced::border::Radius::from(8.0));
            }
            let mut app = sample_api_key_app();
            app.dark = false;
            let theme = ui::theme_for(app.dark);
            let mut renderer = iced::futures::executor::block_on(
                <iced::Renderer as Headless>::new(crate::appearance::UI_FONT, 16.into(), Some("tiny-skia")),
            )
            .unwrap();
            let mut ui = iced_runtime::UserInterface::build(
                api_key_editor(&app),
                iced::Size::new(600.0, 320.0),
                iced_runtime::user_interface::Cache::new(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &theme,
                &iced_core::renderer::Style { text_color: theme.palette().text },
                iced::mouse::Cursor::Unavailable,
            );
            let clear = Color::from_rgb8(255, 0, 255);
            let pixels = renderer.screenshot(iced::Size::new(600, 320), 1.0, clear);
            let pixel = |x: usize, y: usize| pixels[(y * 600 + x) * 4..][..3].to_vec();
            let edge = pixel(300, 0);
            let interior = pixel(300, 6);
            assert_ne!(interior, [255, 0, 255], "editor paints a grouped background fill");
            assert_ne!(edge, [255, 0, 255], "editor paints a top border edge");
            assert_ne!(edge, interior, "editor border contrasts with its background fill");
        });
    }

    #[test]
    fn api_keys_handles_unsaved_endpoint_and_portal_modes() {
        use super::super::models::selected_endpoint_profile;
        use crate::interaction_tests::{element_texts, isolated_ui_test};
        use mercury_engine::ProviderKind;
        isolated_ui_test(|| {
            let mut app = sample_api_key_app();
            for selection in [None, Some("missing".into())] {
                app.models.selected_endpoint = selection;
                assert!(selected_endpoint_profile(&app).is_none());
                let editor_labels = element_texts(api_key_editor(&app));
                assert!(editor_labels.iter().any(|s| s == "Custom endpoint"), "{editor_labels:?}");
                assert!(!editor_labels.iter().any(|s| s == "In use"), "{editor_labels:?}");
                assert!(!editor_labels.iter().any(|s| s == "Remove"), "{editor_labels:?}");
                let page_labels = element_texts(api_keys(&app));
                assert!(page_labels.iter().any(|s| s == "Studio primary"));
                assert!(page_labels.iter().any(|s| s == "Key saved"));
                assert!(page_labels.iter().any(|s| s == "No key"));
                assert!(page_labels.iter().any(|s| s == "Discover models"));
            }

            let mut portal_app = sample_api_key_app();
            portal_app.config.kind = ProviderKind::Auto;
            portal_app.config.base_url = mercury_engine::portal::INFERENCE.into();
            assert!(portal_app.is_portal());
            let portal_labels = element_texts(api_keys(&portal_app));
            assert!(portal_labels.iter().any(|s| s == "Studio primary"));
            assert!(portal_labels.iter().any(|s| s == "In use"));
            assert!(portal_labels.iter().any(|s| s == "CLIProxyAPI local"));
            assert!(!portal_labels.iter().any(|s| s == "Discover models"));
            assert!(!portal_labels.iter().any(|s| s == "Save"));
        });
    }

    #[test]
    fn api_key_editor_keeps_input_focus_when_selected_endpoint_swaps() {
        use super::super::models::Action;
        use crate::interaction_tests::isolated_ui_test;
        use iced::advanced::{clipboard, mouse, renderer::Headless, widget::operation::focusable};
        use iced_runtime::{UserInterface, user_interface::Cache};
        isolated_ui_test(|| {
            let mut app = sample_api_key_app();
            let size = iced::Size::new(600.0, 400.0);
            let mut renderer = iced::futures::executor::block_on(
                <iced::Renderer as Headless>::new(crate::appearance::UI_FONT, 16.into(), Some("tiny-skia")),
            )
            .unwrap();
            let mut ui = UserInterface::build(api_key_editor(&app), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut focusable::focus(iced::advanced::widget::Id::new(PROVIDER_ENDPOINT_NAME_INPUT)),
            );
            let mut cache = ui.into_cache();
            for next in [Some("proxy-1".into()), None] {
                app.models.selected_endpoint = next;
                let mut ui = UserInterface::build(api_key_editor(&app), size, cache, &mut renderer);
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[key_x_event()],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                assert!(matches!(
                    messages.as_slice(),
                    [Message::Models(Action::Name(v))] if v.contains('x')
                ));
                cache = ui.into_cache();
            }
        });
    }

    #[test]
    fn saved_google_ai_studio_renders_polished_provider_header_without_raw_url() {
        use super::super::models::Action;
        use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};
        use mercury_engine::{GOOGLE_AI_STUDIO, ProviderKind, credentials::EndpointProfile};
        isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.portal_connected = false;
            app.config.kind = ProviderKind::Auto;
            app.config.base_url = GOOGLE_AI_STUDIO.into();
            app.config.api_key = "sk-gemini".into();
            app.config.model = "models/gemini-2.5-pro".into();
            app.models.endpoint_name = "Google AI Studio".into();
            app.models.selected_endpoint = Some("gemini-1".into());
            app.models.endpoints = vec![EndpointProfile {
                id: "gemini-1".into(),
                name: "Custom endpoint".into(),
                base_url: GOOGLE_AI_STUDIO.into(),
                model: "models/gemini-2.5-pro".into(),
                has_key: true,
                kind: ProviderKind::Auto,
                protocol: None,
                native: None,
            }];

            let labels = element_texts(api_key_editor(&app));
            assert!(labels.iter().any(|s| s == "Google AI Studio"), "{labels:?}");
            assert!(!labels.iter().any(|s| s == "Custom endpoint"), "stale custom label should not appear: {labels:?}");
            assert!(!labels.iter().any(|s| s == GOOGLE_AI_STUDIO), "built-in provider header hides raw base URL: {labels:?}");
            assert!(labels.iter().any(|s| s == "In use"), "{labels:?}");
            assert!(labels.iter().any(|s| s == "Remove"), "{labels:?}");
            assert!(matches!(
                click_label(api_key_editor(&app), "Remove").as_slice(),
                [Message::Models(Action::RemoveEndpoint(id))] if id == "gemini-1"
            ));

            app.running = true;
            assert!(click_label(api_key_editor(&app), "Remove").is_empty());
            app.running = false;

            app.models.endpoints[0].name = "Work Gemini".into();
            let renamed = element_texts(api_key_editor(&app));
            assert!(renamed.iter().any(|s| s == "Work Gemini"), "{renamed:?}");
            assert!(!renamed.iter().any(|s| s == GOOGLE_AI_STUDIO), "{renamed:?}");
        });
    }
}
