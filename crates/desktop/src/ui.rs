//! Native projection of the official desktop shell (apps/desktop/src).
//! Palette: shared/src/theme-presets.ts; geometry: shell/titlebar.ts and styles.css.
use crate::i18n::tr;
use super::*;
use crate::appearance::text;
use mercury_engine::Status;
use super::chat_scroll::Direction;
use super::accessibility::Reply;
use iced::{Alignment, Background, Border, Color, Fill, Font, Length, Padding,
    widget::{button, column, container, mouse_area, responsive, row, rule, scrollable, stack, text_input, tooltip, Space}};

mod brand;
mod selection;
pub(super) use brand::brand_icon;

fn selection_message(action: selection::Action) -> Message {
    match action {
        selection::Action::Copy(value) => Message::Copy(value),
        selection::Action::Link(url) => Message::Link(url),
    }
}

pub(super) const REPAIR_INPUT: &str = "mercury-workspace-destination";

mod remote_inbox {
    use super::{Element, Fill, button, column, container, row, scrollable, text, tr};
    use crate::remote::inbox::{Action, Inbox};

    impl Inbox {
        pub fn list(&self, current: bool) -> Element<'_, Action> {
            let mut rows = column![button(tr("Refresh")).on_press(Action::Refresh)].spacing(8);
            if current {
                rows = rows.push(text(format!("{} · {}", tr("Inbox"), self.page.unread_count)).size(15));
                for item in &self.page.items {
                    let dot = if item.unread { "● " } else { "" };
                    rows = rows.push(button(column![text(format!("{dot}{}", item.job_name)).size(14), text(&item.preview).size(12)].spacing(4))
                        .width(Fill).on_press_maybe((!self.busy).then(|| Action::Read(self.request, item.id.clone()))));
                }
                if self.page.next_offset.is_some() {
                    rows = rows.push(button(tr("Load older results")).on_press_maybe((!self.busy).then_some(Action::More(self.request))));
                }
            }
            scrollable(rows).height(Fill).into()
        }

        pub fn detail(&self, current: bool) -> Element<'_, Action> {
            let mut body = column![text(tr("Inbox")).size(22)].spacing(10);
            if !current || self.error.is_some() {
                body = body.push(text(tr("Remote Inbox unavailable"))).push(button(tr("Refresh")).on_press(Action::Refresh));
                if current && let Some(reason) = &self.error { body = body.push(text(reason).size(13)); }
            } else if self.busy {
                body = body.push(text(tr("Loading Inbox...")));
            } else if let Some(item) = self.item() {
                let mut links = column![button(tr("Show run")).on_press(Action::Run(self.request))].spacing(6);
                for (id, label) in [(&item.session_id, tr("Open result chat")), (&item.routine_session_id, tr("Routine chat"))] {
                    if let Some(id) = id {
                        links = links.push(button(label).on_press(Action::Chat(self.request, id.clone())));
                    }
                }
                body = body.push(text(&item.job_name).size(18)).push(text(&item.delivered_at).size(12)).push(links);
                if let Some(run) = &self.run {
                    body = body.push(text(format!("{} · {}", item.run_id, run["status"].as_str().unwrap_or_default())))
                        .push(text(run["finished_at"].as_str().unwrap_or_default()).size(12));
                }
                if let Some(error) = &self.run_error {
                    body = body.push(text(format!("{} · {error}", item.run_id)));
                }
                body = body.push(text(&item.output).size(14));
            } else {
                body = body.push(text(if self.page.items.is_empty() { tr("No results yet") } else { tr("Select a result") }));
            }
            container(scrollable(body).height(Fill)).padding(16).width(Fill).height(Fill).into()
        }

        pub fn view(&self, current: bool) -> Element<'_, Action> {
            row![container(self.list(current)).width(260), self.detail(current)].spacing(12).height(Fill).into()
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub background: Color, pub sidebar: Color, pub foreground: Color, pub secondary: Color,
    pub muted: Color, pub accent: Color, pub border: Color, pub card: Color,
}
impl Palette {
    /// The foreground at `alpha` over the page background, resolved to an opaque colour: iced
    /// blends translucent colours in linear light, so CSS's sRGB ink ladder would read too bright.
    pub fn ink(&self, alpha: f32) -> Color { appearance::srgb_mix(self.background, self.foreground, alpha) }
    fn notice_ink(&self, error: bool) -> Color {
        shell_art::small_text(if error { hex(0xcf222e) } else { self.muted }, self.background)
    }
}
#[cfg(test)]
#[test]
fn notices_use_the_error_or_muted_ink_adjusted_for_their_panel() {
    for background in [Color::BLACK, Color::WHITE] {
        let p = Palette { background, muted: hex(0x888888), ..palette(false) };
        assert_eq!(p.notice_ink(true), shell_art::small_text(hex(0xcf222e), background));
        assert_eq!(p.notice_ink(false), shell_art::small_text(p.muted, background));
        assert_ne!(p.notice_ink(true), p.notice_ink(false));
    }
}

const fn hex(value: u32) -> Color {
    Color::from_rgb(((value >> 16) & 255) as f32 / 255.0, ((value >> 8) & 255) as f32 / 255.0, (value & 255) as f32 / 255.0)
}
pub(super) fn palette(dark: bool) -> Palette {
    appearance::palette(dark)
}
pub(super) fn theme_for(dark: bool) -> Theme {
    let p = palette(dark);
    let palette = iced::theme::Palette {
        background: p.background, text: p.foreground, primary: shell_art::accent().fill(),
        success: if dark { hex(0x3fb950) } else { hex(0x1f8a65) }, danger: if dark { hex(0xf85149) } else { hex(0xcf222e) }, warning: hex(0xc08532),
    };
    Theme::custom_with_fn(if dark { "Nous Dark" } else { "Nous Light" }, palette, move |palette| {
        // Iced derives its surface steps by lightening the base in Oklch with the hue kept, which
        // on the navy stage turns every field, scrollbar and pick list saturated blue. The
        // redesign's steps are its neutral ink ladder over the ground, mixed in sRGB.
        use iced::theme::palette::{Background, Extended, Pair, Secondary};
        let mut extended = Extended::generate(palette);
        let step = |alpha: f32| Pair::new(p.ink(alpha), p.foreground);
        extended.background = Background {
            base: Pair::new(p.background, p.foreground), weakest: step(0.03), weaker: step(0.05), weak: step(0.07),
            neutral: step(0.09), strong: step(0.12), stronger: step(0.16), strongest: step(0.22),
        };
        extended.secondary = Secondary { base: Pair::new(p.ink(0.45), p.foreground), weak: step(0.10), strong: Pair::new(p.ink(0.6), p.foreground) };
        extended
    })
}

fn agent_pty_session_id(turn: &mercury_engine::Turn, tool_id: &str, name: &str, result: &str) -> Option<String> {
    if name != "terminal" {
        return None;
    }
    let requested_pty = turn.entries.iter().any(|entry| {
        let mercury_engine::Entry::Assistant { calls, .. } = entry else { return false };
        calls.iter().any(|call| {
            if call.id != tool_id || call.name != "terminal" {
                return false;
            }
            serde_json::from_str::<serde_json::Value>(&call.arguments).is_ok_and(|args| {
                args["background"] == true && args["pty"] == true
            })
        })
    });
    if !requested_pty {
        return None;
    }
    let id = serde_json::from_str::<serde_json::Value>(result).ok()?
        .get("session_id")?.as_str()?.to_owned();
    mercury_engine::herdr::valid_id(&id).then_some(id)
}

pub(super) fn tool_failed(name: &str, result: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(result).is_ok_and(|value| {
        value.get("error").is_some()
            // MCP names come from the client, and `isError` belongs to its result
            // envelope. A native tool's arbitrary JSON is not an MCP status.
            || (name.starts_with("mcp_") && name.contains("__")
                && value["content"].is_array() && value["isError"] == true)
    })
}

#[cfg(test)]
mod agent_pty_tests {
    use super::*;

    fn turn(arguments: &str) -> mercury_engine::Turn {
        mercury_engine::Turn { message_times: vec![],
            attachments: vec![],
            prompt: String::new(),
            context: String::new(),
            model: String::new(),
            entries: vec![mercury_engine::Entry::Assistant {
                continuation: None,
                text: String::new(),
                calls: vec![mercury_engine::ToolCall {
                    id: "call-1".into(),
                    name: "terminal".into(),
                    arguments: arguments.into(),
                }],
            }],
            status: Status::Complete,
        }
    }

    #[test]
    fn open_terminal_is_only_offered_for_returned_agent_pty() {
        let id = "A".repeat(43);
        let result = serde_json::json!({"session_id":id}).to_string();
        assert_eq!(
            agent_pty_session_id(&turn(r#"{"background":true,"pty":true}"#), "call-1", "terminal", &result),
            Some("A".repeat(43))
        );
        assert_eq!(
            agent_pty_session_id(&turn(r#"{"background":true,"pty":false}"#), "call-1", "terminal", &result),
            None
        );
        assert_eq!(
            agent_pty_session_id(&turn(r#"{"background":true,"pty":true}"#), "call-1", "process_manage", &result),
            None
        );
        assert_eq!(
            agent_pty_session_id(&turn(r#"{"background":true,"pty":true}"#), "call-1", "terminal", r#"{"session_id":"proc_abc"}"#),
            None
        );
    }
}

impl Mercury {
    /// A plugin's own page. The webview covers the pane (webview.rs).
    fn plugin_page_view(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let title = self.plugin_page.as_ref().map_or(tr("Plugin"), |(id, _)| id.as_str());
        let mut body = column![row![text(title).size(18).font(medium()), Space::new().width(Fill),
            button(text(tr("Back to plugins")).size(12)).style(quiet_button).on_press(Message::Navigate(Screen::Tools))].align_y(Alignment::Center)].spacing(8).padding(16).height(Fill);
        if let Some(link) = self.webview.offered_link() {
            body = body.push(row![text(tr("This page wants to open")).size(12).color(p.muted), text(link.chars().take(80).collect::<String>()).size(12), Space::new().width(Fill),
                button(text(tr("Open in browser")).size(12)).padding([4, 10]).on_press(Message::OpenPluginLink(link.clone()))].spacing(6).align_y(Alignment::Center));
        }
        body.push(container(Space::new().width(Fill).height(Fill)).id(super::webview::PANE).width(Fill).height(Fill)
            .style(move |_| container::Style { background: Some(p.background.into()), ..Default::default() }))
            .push(text(tr("This page runs without network access or access to your chats and files.")).size(11).color(p.muted)).into()
    }

    pub(super) fn read_surface<M: Send + 'static>(&self, id: iced::window::Id) -> Task<M> {
        if self.webview.window != Some(id) || !accessibility::active(id) { return Task::none(); }
        accessibility::read(id)
    }

    pub(super) fn reader_fields(&self) -> accessibility::Fields {
        use super::settings;
        use accessibility::Field;
        let revision = accessibility::revision();
        // Only these three plain-text inputs expose values. Other controls carry labels only.
        let mut composer = Field::named(super::COMPOSER_ID, tr("Give Mercury a task"));
        composer.role = accesskit::Role::MultilineTextInput;
        composer.value = Some(self.composer.text());
        if self.current.is_some() {
            let status = if self.chat.ready { tr("Ready") } else { tr("Unavailable") };
            composer.description = Some(format!("{} · {status}", tr("Gateway")));
        }
        let mut palette = Field::named(commands::INPUT_ID, tr("Search sessions, views, and actions"));
        palette.value = Some(self.commands.query.clone());
        palette.description = self.commands.selected_label(self.artwork.is_some()).map(str::to_owned);
        let mut models = Field::named(models::SEARCH_INPUT, tr("Search models…"));
        models.value = Some(self.models.query.clone());
        let mut key = Field::named(settings::PROVIDER_API_KEY_INPUT, tr("API key"));
        key.role = accesskit::Role::PasswordInput;
        accessibility::Fields {
            revision,
            entries: vec![
                composer, palette, models,
                Field::named(settings::PROVIDER_ENDPOINT_NAME_INPUT, tr("Endpoint name")),
                Field::named(settings::PROVIDER_BASE_URL_INPUT, tr("Base URL")),
                key,
                Field::named(settings::PROVIDER_MODEL_INPUT, tr("Model ID")),
                Field::named(models::MODEL_ID_INPUT, tr("Custom model ID")),
                Field::named(REPAIR_INPUT, tr("Destination folder on the chat’s machine")),
            ],
        }
    }

    pub(super) fn view_window(&self, window: iced::window::Id) -> Element<'_, Message> {
        if self.overlays.pet == Some(window) { return super::overlays::pet_view(self); }
        if self.overlays.wake == Some(window) { return super::overlays::wake_view(self); }
        // The HUD paints its own (translucent) band over the native frost.
        if self.hud.window == Some(window) && super::hud_native::FADES { return self.hud_view(); }
        let p = palette(self.dark);
        let page = if self.quick_entry.window == Some(window) { super::quick_entry::view(self) }
            else if self.hud.window == Some(window) { self.hud_view() } else { self.view() };
        let page = if self.webview.window == Some(window) {
            accessibility::fields(page, || (self.appearance.preferences.ui_scale as f32 / 100.0, self.reader_fields()))
        } else { page };
        let frame = container(page).width(Fill).height(Fill).style(move |_| container::background(p.background));
        if self.webview.window == Some(window) { frame.id(accessibility::MAIN).into() } else { frame.into() }
    }
    pub(super) fn has_local_jobs(&self) -> bool {
        !self.remote_routines() && !self.scheduled.jobs().is_empty()
    }

    fn inbox_current(&self) -> bool {
        self.inbox_connection().is_some_and(|c| self.scheduled.remote.matches(&c))
    }

    fn routine_list(&self, dark: bool) -> Element<'_, Message> {
        if self.remote_routines() {
            let list = self.scheduled.remote.list(self.inbox_current());
            return self.page_panel_with(tr("Inbox"), None, None, None, list.map(|a| Message::Scheduled(scheduled::Action::Remote(a))));
        }
        self.page_panel(tr("Routines"),
            ("add", tr("New routine"), self.scheduled.can_create().then_some(Message::Scheduled(scheduled::Action::New))),
            self.scheduled.portal_list(dark).map(Message::Scheduled))
    }

    fn routine_stage(&self, portal: bool) -> Element<'_, Message> {
        if self.remote_routines() {
            let inbox = &self.scheduled.remote;
            let current = self.inbox_current();
            let stage = if portal { inbox.detail(current) } else { inbox.view(current) };
            return stage.map(|a| Message::Scheduled(scheduled::Action::Remote(a)));
        }
        let stage = if portal { self.scheduled.portal_stage(self.dark) } else { self.scheduled.view() };
        stage.map(Message::Scheduled)
    }

    /// In the portal shell Routines and the agents overview are rail destinations: pages, not
    /// cards floating over the chat. The view and the reveal (`floating_surface`) both ask here.
    fn portal_page(&self) -> bool { self.artwork.is_some() && matches!(self.screen, Screen::Cron | Screen::Agents) }

    /// The floating surface on screen, if any: an overlay card, a menu or the model picker. A new
    /// one starts its reveal (motion.rs).
    pub(super) fn floating_surface(&self) -> Option<String> {
        let portal_page = self.portal_page();
        let overlay = !portal_page && matches!(self.screen, Screen::Workspaces | Screen::About | Screen::CommandCenter | Screen::Agents | Screen::Cron);
        if self.models.picker { return Some("models".into()); }
        if overlay { return Some(format!("{:?}", self.screen)); }
        if self.layout_menu { return Some("layout".into()); }
        self.statusbar.menu.map(|menu| format!("{menu:?}"))
    }

    pub(super) fn view(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let portal_page = self.portal_page();
        // Agents is a list→detail page: in the portal its roster rides the frame's leading panel.
        let portal_list_page = self.artwork.is_some() && matches!(self.screen, Screen::Profiles | Screen::Cron);
        let overlay = !portal_page && matches!(self.screen, Screen::Provider | Screen::Import | Screen::Workspaces | Screen::About | Screen::CommandCenter | Screen::Agents | Screen::Cron);
        let body: Element<'_, _> = match self.screen {
            Screen::Cron if portal_page => page_stage(self.routine_stage(true)),
            Screen::Agents if portal_page => container(command_center::agents(self)).padding(Padding { top: 24.0, right: 28.0, bottom: 16.0, left: 28.0 }).height(Fill).into(),
            Screen::Tools => self.capabilities(),
            Screen::Messaging | Screen::Webhooks => {
                let tabs = super::portal_shell::page_tabs(vec![
                    (tr("Messaging"), None, Some(Message::Navigate(Screen::Messaging)), self.screen == Screen::Messaging),
                    (tr("Webhooks"), None, Some(Message::Navigate(Screen::Webhooks)), self.screen == Screen::Webhooks),
                ], self.dark);
                let content = if self.screen == Screen::Messaging {
                    self.messaging.view(self.dark).map(Message::Messaging)
                } else { super::webhooks::view(self) };
                column![page_title(tr("Connections")),
                    container(tabs).padding(Padding { right: 40.0, bottom: 12.0, left: 40.0, ..Padding::ZERO }), content,
                ].height(Fill).into()
            },
            Screen::Profiles if portal_list_page => page_stage(super::profiles::portal_stage(self)),
            Screen::Profiles => column![page_title(tr("Agents")), super::profiles::view(self)].height(Fill).into(),
            Screen::Starmap => column![page_title(tr("Star map")), super::starmap::view(self)].height(Fill).into(),
            Screen::PluginPage => self.plugin_page_view(),
            Screen::Pets => column![page_title(tr("Pets")), super::pets::view(self)].height(Fill).into(),
            Screen::Artifacts if self.artwork.is_some() => page_stage(self.artifacts.portal_stage(self.dark).map(Message::Artifacts)),
            Screen::Artifacts => self.artifacts(),
            Screen::Bots => bots::view(self),
            _ => self.chat(),
        };
        let body = if self.backdrop && let Some(handle) = &self.backdrop_image {
            let background=widget::image(handle.clone()).width(Fill).height(Fill).content_fit(iced::ContentFit::Cover).opacity(0.025_f32);
            stack![background,body].width(Fill).height(Fill).into()
        } else {body};
        let portal = self.artwork.is_some(); let dark = self.dark;
        // The portal frame paints the stage veil under this column (portal_shell.rs).
        // In the portal shell only the chat stage has a chat bar; a page brings its own header.
        let chat_stage = matches!(self.screen, Screen::Chat | Screen::Files | Screen::Git | Screen::Terminal);
        let chat: Element<'_, Message> = if portal && !overlay && !chat_stage { body }
            else { container(column![if portal { self.portal_header() } else { self.header(overlay) }, body].width(Fill).height(Fill)).into() };
        let main: Element<'_, Message> = if let Some(preview) = self.files.preview_view() {
            row![container(chat).width(iced::Length::FillPortion(1)), hairline(p),
                container(preview.map(Message::Files)).width(iced::Length::FillPortion(1))].height(Fill).into()
        } else { chat };
        // Settings is a page in the redesign: its nav panel and column replace the chat columns.
        let settings_page = matches!(self.screen, Screen::Provider | Screen::Import);
        let mut panes = row![].height(Fill);
        if portal {
            let stage = if !settings_page { main } else if self.screen == Screen::Import { settings::imports(self) } else { settings::provider(self) };
            // A list→detail page carries its list in the frame's leading panel, as Chats does.
            let page_panel = match self.screen {
                Screen::Cron => Some(self.routine_list(dark)),
                Screen::Profiles => Some(self.page_panel(tr("Agents"), ("add", tr("New agent"), Some(Message::Profile(super::profiles::Action::New))), super::profiles::portal_list(self))),
                Screen::Artifacts => Some(self.page_panel_with(tr("Library"), Some(self.artifacts.portal_summary()),
                    Some(super::artifacts::Artifacts::portal_search(dark).map(Message::Artifacts)), None, self.artifacts.portal_panel(dark).map(Message::Artifacts))),
                _ => None,
            };
            panes = panes.push(self.portal_frame(stage, chat_stage || (overlay && !settings_page), page_panel));
        } else if settings_page {
            panes = panes.push(if self.screen == Screen::Import { settings::imports(self) } else { settings::provider(self) });
        } else {
        if !self.flipped && self.sidebar_open { panes = panes.push(self.sidebar()).push(hairline(p)); }
        if self.flipped && let Some(pane) = self.right_pane { panes = panes.push(self.right_sidebar(pane)).push(hairline(p)); }
        panes = panes.push(main);
        if !self.flipped && let Some(pane) = self.right_pane { panes = panes.push(hairline(p)).push(self.right_sidebar(pane)); }
        if self.flipped && self.sidebar_open { panes = panes.push(hairline(p)).push(self.sidebar()); }
        }
        // Above the panes of every screen, so a window that opens on a settings page shows it too.
        let recovery = column![].extend(self.recovery_notice.as_deref().map(|notice| self.recovery_notice_view(notice)));
        let mut parts = column![recovery, panes];
        if !portal { parts = parts.push(self.statusbar()); }
        let base = container(parts).width(Fill).height(Fill)
            .style(move |_| container::Style { background: (!portal).then(|| p.background.into()), text_color: Some(p.foreground), ..Default::default() });
        let mut layers = stack![];
        if portal && let Some(artwork) = self.artwork { layers = layers.push(shell_art::layer(shell_art::for_mode(artwork, dark), dark)); }
        let mut layers = layers.push(base);
        if overlay && !settings_page {
            let card = match self.screen {
                Screen::Provider => settings::provider(self), Screen::Import => settings::imports(self),
                Screen::CommandCenter => command_center::view(self), Screen::Agents => command_center::agents(self),
                Screen::Cron => self.routine_stage(false),
                Screen::Workspaces => self.workspaces(), _ => self.about(),
            };
            let scrim = self.reveal.scrim(0.22);
            layers = layers.push(container(Space::new().width(Fill).height(Fill))
                .style(move |_| container::background(Color::BLACK.scale_alpha(scrim))))
                .push(container(self.reveal.surface(card, p.background, 8.0)).id(accessibility::FRONT).width(Fill).height(Fill)
                .padding(Padding { top: 32.0 + self.reveal.rise(), right: 46.0, bottom: 46.0 - self.reveal.rise(), left: 46.0 }));
        } else if self.layout_menu {
            let menu = container(column![text(tr("Layout")).size(12).font(medium()),
                menu_action("layout-sidebar-left", tr("Sessions"), Message::ToggleSidebar, p),
                menu_action("files", tr("Files"), Message::Navigate(Screen::Files), p),
                menu_action("git-branch", tr("Review"), Message::Navigate(Screen::Git), p),
                menu_action("terminal", tr("Terminal"), Message::Navigate(Screen::Terminal), p),
                menu_action("arrow-swap", tr("Flip panes"), Message::FlipPanes, p),
            ].spacing(4)).padding(8).width(200).style(move |_| panel(p.background, 6.0, Some(p.border)));
            layers = layers.push(container(self.reveal.surface(menu.into(), p.background, 6.0)).id(accessibility::FRONT).width(Fill).height(Fill).align_right(Fill)
                .padding(Padding { top: 34.0 + self.reveal.rise(), right: 14.0, bottom: 0.0, left: 0.0 }));
        }
        if !overlay && let Some(menu) = self.statusbar.menu {
            layers = layers.push(mouse_area(container(self.reveal.surface(self.statusbar_popup(menu), p.background, 6.0)).id(accessibility::FRONT).width(Fill).height(Fill).align_right(Fill).align_bottom(Fill)
                .padding(Padding { top: 0.0, right: 6.0, bottom: 22.0 - self.reveal.rise(), left: 6.0 })).on_press(Message::Statusbar(statusbar::Action::Close)));
        }
        if self.onboarding.open { layers = layers.push(accessibility::foreground(onboarding::view(self))); }
        if self.commands.is_open() { layers = layers.push(accessibility::foreground(self.commands.view(self.dark, portal).map(Message::Commands))); }
        if self.models.picker {
            let scrim = self.reveal.scrim(0.22);
            layers = layers.push(container(Space::new().width(Fill).height(Fill))
                .style(move |_| container::background(Color::BLACK.scale_alpha(scrim))))
                .push(container(self.reveal.surface(models::picker(self), p.background, 8.0)).id(accessibility::FRONT).width(Fill).height(Fill).center_x(Fill).center_y(Fill)
                    .padding(Padding { top: 24.0 + 2.0 * self.reveal.rise(), right: 24.0, bottom: 24.0, left: 24.0 }));
        }
        if let Some(anchor)=self.reasoning.anchor && self.screen==Screen::Chat {layers=layers.push(accessibility::foreground(reasoning::overlay(self,anchor,false)));}
        if portal && let Some(tray) = { let (left, bottom) = Self::tray_anchor(); super::tray::popover(self, left, bottom) } { layers = layers.push(accessibility::foreground(tray)); }
        if let Some(dialog) = super::usage_stats::dialog(self) { layers = layers.push(accessibility::foreground(dialog)); }
        if let Some(pane) = super::bot_screen::pane(self) { layers = layers.push(accessibility::foreground(pane)); }
        // The Library's full-window image view covers the whole window, rails included.
        if portal && self.screen == Screen::Artifacts && let Some(lightbox) = self.artifacts.portal_lightbox() { layers = layers.push(accessibility::foreground(lightbox.map(Message::Artifacts))); }
        if self.tls_prompt.is_some() { layers = layers.push(accessibility::foreground(super::tls_prompt::view(self))); }
        if super::window_frame::INTEGRATED { layers = layers.push(self.window_frame.layer(self.dark, portal)); }
        layers.width(Fill).height(Fill).into()
    }

    /// Sidebar › Cron jobs (app/chat/sidebar/cron-jobs-section.tsx): soonest
    /// first, a state dot and countdown per job, Run now / Manage on hover, the
    /// full menu on right-click, and a peek at the last five runs.
    pub(super) fn cron_section(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let ui_state = &self.cron_ui;
        let now = chrono::Utc::now();
        let next = |j: &mercury_engine::cron::Job| j.next_run_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&chrono::Utc));
        let mut jobs: Vec<&mercury_engine::cron::Job> = self.scheduled.jobs().iter().collect();
        jobs.sort_by(|a, b| match (next(a), next(b)) { (Some(x), Some(y)) if x != y => x.cmp(&y), (None, Some(_)) => std::cmp::Ordering::Greater, (Some(_), None) => std::cmp::Ordering::Less, _ => a.title().cmp(b.title()) });
        let header = button(row![text(spaced(tr("CRON JOBS"))).size(10).font(medium()).color(p.accent), text(jobs.len().to_string()).size(10).color(p.muted),
            icon(if ui_state.open { "chevron-down" } else { "chevron-right" }, 10, p.muted)].spacing(6).align_y(Alignment::Center))
            .padding([6, 4]).style(button::text).on_press(Message::Cron(CronUi::Toggle));
        let mut col = column![header].spacing(1);
        if !ui_state.open { return col.into(); }
        let relative = |secs: i64| { let a = secs.abs(); if a < 60 { "now".to_owned() } else if a < 3600 { format!("{}m", a / 60) } else if a < 86_400 { format!("{}h", a / 3600) } else { format!("{}d", a / 86_400) } };
        for job in jobs.iter().take(ui_state.visible) {
            let id = job.id.clone();
            let running = self.scheduled.running_for(&id);
            let paused = job.state == "paused" || !job.enabled;
            let failed = job.last_status.as_deref().is_some_and(|s| matches!(s, "error" | "failed")) || job.state == "error";
            let (dot, meta) = if let Some(secs) = running { (p.accent, crate::tr_format!("Running · {}", "运行中 · {}", "執行中 · {}", if secs >= 60 { format!("{}m", secs / 60) } else { format!("{secs}s") })) }
                else if job.state == "completed" { (p.muted, tr("Completed").into()) }
                else if paused { (Color::from_rgb8(0xc2, 0x7c, 0x0e), tr("Paused").into()) }
                else if failed { (Color::from_rgb8(0xd1, 0x43, 0x43), tr("Failed").into()) }
                else if let Some(t) = next(job) { let d = (t - now).num_seconds(); if d < -60 { (Color::from_rgb8(0xd1, 0x43, 0x43), crate::tr_format!("Overdue {}", "已逾期 {}", "已逾期 {}", relative(d))) } else { (Color::from_rgb8(0x1f, 0x8a, 0x65), crate::tr_format!("in {}", "{} 后", "{} 後", relative(d))) } }
                else { (p.muted, "—".into()) };
            let hovered = ui_state.hover.as_deref() == Some(id.as_str());
            let peeking = ui_state.peek.as_deref() == Some(id.as_str());
            let trailing: Element<'_, Message> = if job.import_review_pending() {
                button(text(tr("Review")).size(11)).padding(3).style(quiet_button)
                    .on_press(Message::Cron(CronUi::Manage(id.clone()))).into()
            } else if hovered {
                row![tooltip(button(icon("zap", 11, p.muted)).padding(3).style(quiet_button).on_press_maybe(running.is_none().then(|| Message::Cron(CronUi::Trigger(id.clone())))), text(tr("Trigger now")).size(11), tooltip::Position::Top),
                    tooltip(button(icon("watch", 11, p.muted)).padding(3).style(quiet_button).on_press(Message::Cron(CronUi::Manage(id.clone()))), text(tr("Manage")).size(11), tooltip::Position::Top)].spacing(1).into()
            } else { text(meta).size(10).color(p.muted).into() };
            let dot_size = if running.is_some() { 7.0 } else { 5.0 };
            let body = button(row![container(Space::new().width(dot_size).height(dot_size)).style(move |_| panel(dot, 4.0, None)),
                text(short(job.title(), 22)).size(13).width(Fill),
                icon(if peeking { "chevron-down" } else { "chevron-right" }, 10, if hovered || peeking { p.muted } else { Color::TRANSPARENT })].spacing(8).align_y(Alignment::Center))
                .padding([4, 6]).width(Fill).style(button::text).on_press(Message::Cron(CronUi::Peek(id.clone())));
            let line = row![body, trailing].spacing(4).align_y(Alignment::Center).height(27);
            col = col.push(mouse_area(container(line).style(move |_| panel(if hovered { p.ink(0.05) } else { Color::TRANSPARENT }, 5.0, None)))
                .on_enter(Message::Cron(CronUi::Hover(Some(id.clone())))).on_exit(Message::Cron(CronUi::Hover(None))).on_right_press(Message::Cron(CronUi::Menu(id.clone()))));
            if ui_state.menu.as_deref() == Some(id.as_str()) {
                let mut menu = column![].spacing(1);
                if !job.import_review_pending() {
                    menu = menu
                        .push(menu_action("zap", tr("Trigger now"), Message::Cron(CronUi::Trigger(id.clone())), p))
                        .push(menu_action(if paused { "play" } else { "debug-pause" }, if paused { tr("Resume") } else { tr("Pause") }, Message::Cron(CronUi::Pause(id.clone(), !paused)), p));
                }
                menu = menu.push(menu_action("watch", tr("Manage"), Message::Cron(CronUi::Manage(id.clone())), p))
                    .push(menu_action("trash", tr("Delete"), Message::Cron(CronUi::Delete(id.clone())), p));
                col = col.push(container(menu).padding(5).width(Fill).style(move |_| panel(p.background, 5.0, Some(p.border))));
            }
            if peeking {
                let runs = self.scheduled.recent_runs(&id, 5);
                let mut peek = column![].spacing(1).padding(Padding { top: 0.0, right: 0.0, bottom: 4.0, left: 22.0 });
                if runs.is_empty() { peek = peek.push(text(tr("No runs yet")).size(11).color(p.muted)); }
                for (_, at) in runs {
                    let when = chrono::DateTime::parse_from_rfc3339(&at).map(|t| t.with_timezone(&chrono::Local).format(tr("%a %b %-d, %H:%M")).to_string()).unwrap_or(at);
                    peek = peek.push(button(text(when).size(11).color(p.muted)).padding([2, 6]).width(Fill).style(quiet_button).on_press(Message::OpenRoutineChat(id.clone())));
                }
                col = col.push(peek);
            }
        }
        if jobs.len() > ui_state.visible {
            col = col.push(button(text(crate::tr_format!("Show {} more", "再显示 {} 项", "再顯示 {} 項", (jobs.len() - ui_state.visible).min(10))).size(11).color(p.muted)).padding([3, 6]).style(button::text).on_press(Message::Cron(CronUi::More)));
        }
        container(col).padding(Padding { top: 10.0, right: 0.0, bottom: 6.0, left: 0.0 }).into()
    }

    fn sidebar(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let top = row![Space::new().width(75), icon_button("layout-sidebar-left", tr("Hide sidebar"), Message::ToggleSidebar, p), Space::new().width(Fill)].height(34).align_y(Alignment::Center);
        let mut new_label = row![
            icon("robot", 16, p.muted),
            text(tr("New session")).size(13),
            Space::new().width(Fill),
        ].spacing(8).align_y(Alignment::Center);
        if let Some(shortcut) = self.shortcuts.shortcut_label(shortcuts::Action::NewSession) {
            new_label = new_label.push(keycap(shortcut, p));
        }
        let mut new_session = button(new_label)
            .height(28).padding([0, 8]).width(Fill).style(quiet_button);
        if !self.running { new_session = new_session.on_press(Message::NewChat); }
        let nav = column![new_session,
            self.nav("symbol-misc", tr("Capabilities"), Screen::Tools), self.nav("comment", tr("Messaging"), Screen::Messaging),
            self.nav("files", tr("Artifacts"), Screen::Artifacts), self.nav("watch", tr("Routines"), Screen::Cron), self.nav("plug", tr("Webhooks"), Screen::Webhooks), self.nav("account", tr("Profiles"), Screen::Profiles), self.nav("sparkle", tr("Star map"), Screen::Starmap),
        ].spacing(1);
        let search = row![icon("search", 14, p.muted), text_input(tr("Search sessions…"), &self.search).id("mercury-session-search").on_input(Message::Search).size(13).padding([5, 0]).style(search_input)]
            .spacing(7).align_y(Alignment::Center);
        let mut pinned = column![section_label(tr("PINNED"), None, p)].spacing(2);
        let mut chats = column![].spacing(1);
        let query = self.search.to_lowercase();
        let visible: Vec<_> = self.sessions.iter().filter(|s| self.visible_session(s)).collect();
        if visible.is_empty() {
            let empty = if !query.is_empty() {
                tr("No sessions match this search.")
            } else if self.archive_filter == ArchiveFilter::Active && self.has_archived_sessions {
                tr("No active sessions")
            } else {
                tr("No sessions yet")
            };
            chats = chats.push(container(text(empty).size(12).color(p.muted)).padding([10, 8]));
            if query.is_empty() && self.archive_filter == ArchiveFilter::Active && self.has_archived_sessions {
                chats = chats.push(container(
                    button(row![icon("archive", 12, p.muted), text(tr("View archived sessions")).size(12).color(p.muted)].spacing(6).align_y(Alignment::Center))
                        .on_press(Message::ArchiveFilter(ArchiveFilter::Archived)).padding([5, 8]).style(quiet_button),
                ).padding([0, 4]));
            }
        }
        // Date dividers apply to the flat recents list in a time ordering, not to pins or search results.
        let order = self.session_order;
        let mut recents: Vec<_> = visible.iter().filter(|s| !s.pinned).copied().collect();
        order.sort(&mut recents);
        let times: Option<Vec<_>> = recents.iter().map(|s| order.time(s).map(date_groups::millis)).collect();
        let labels = match times {
            Some(times) if query.is_empty() => date_groups::dividers(&times, chrono::Utc::now().timestamp_millis()),
            _ => vec![None; recents.len()],
        };
        for summary in visible.iter().filter(|s| s.pinned) { pinned = pinned.push(self.session_row(summary)); }
        for (summary, label) in recents.into_iter().zip(labels) {
            if let Some(label) = label {
                chats = chats.push(container(text(label).size(11).color(p.muted)).padding(Padding { top: 10.0, right: 8.0, bottom: 3.0, left: 8.0 }));
            }
            chats = chats.push(self.session_row(summary));
        }
        if !self.sessions.iter().any(|summary| summary.pinned) {
            pinned = pinned.push(container(row![icon("pinned", 11, p.muted), text(tr("Shift-click a chat to pin")).size(12).color(p.muted)].spacing(7)).padding([4, 8]));
        }
        let count = format!("{}", self.sessions.iter().filter(|s| !s.pinned && self.visible_session(s)).count());
        let projects_label = if self.chat.is_remote() { tr("Gateway scopes") } else { tr("New project") };
        let sessions_header = row![section_label(if self.search.is_empty() { tr("SESSIONS") } else { tr("RESULTS") }, Some(count), p),
            Space::new().width(Fill), icon_button("add", projects_label, Message::Navigate(Screen::Workspaces), p),
            icon_button("list-filter", tr("Session filters"), Message::ToggleSessionFilter, p)].align_y(Alignment::Center);
        let rail = row![
            button(icon("home", 14, p.foreground)).on_press(if self.connections.config.mode == super::connections::Mode::Local { Message::SelectWorkspace(None) } else { Message::GatewayScope(None) }).padding(4).style(move |theme, status| nav_button(theme, status, true)),
            Space::new().width(Fill),
            icon_button("add", projects_label, Message::Navigate(Screen::Workspaces), p),
            icon_button("cloud", tr("Gateways"), Message::SettingsView(settings::View::Gateways), p),
            icon_button("ellipsis", tr("Import sessions"), Message::Navigate(Screen::Import), p),
            icon_button("plug", tr("Backend"), Message::Statusbar(statusbar::Action::Backend), p),
        ].spacing(2).align_y(Alignment::Center).height(29);
        let roster = self.bots.roster;
        let tab = |label: &'static str, active: bool, message: Message| button(column![
                container(text(spaced(label)).size(11).font(medium()).color(if active { p.foreground } else { p.muted })).padding([0, 8]).height(26).center_y(26),
                container(Space::new().height(2)).width(Fill).style(move |_| panel(if active { p.accent } else { Color::TRANSPARENT }, 0.0, None))].spacing(0))
            .on_press(message).padding(0).width(Length::Shrink).style(quiet_button);
        let tabs = row![tab(tr("SESSIONS"), !roster, Message::Bot(bots::Action::Roster(false))), tab(tr("BOTS"), roster, Message::Bot(bots::Action::Roster(true)))]
            .height(28).spacing(0).align_y(Alignment::Start);
        if roster {
            let body = column![top, tabs, bots::sidebar(self), container(rail).padding([2, 12])];
            return container(body).width(SIDEBAR_WIDTH).height(Fill).style(move |_| panel(p.sidebar, 0.0, None)).into();
        }
        let no_sessions = self.connections.config.mode == connections::Mode::Local
            && !self.has_archived_sessions
            && self.search.is_empty()
            && self.archive_filter == ArchiveFilter::Active
            && self.sessions.iter().all(|s| !self.visible_session(s));
        let mut body = column![top, tabs, container(nav).padding(Padding { top: 4.0, right: 10.0, bottom: 8.0, left: 10.0 })];
        if self.has_other_machines() {
            body = body.push(container(self.machine_toggle()).padding([0, 10]));
        }
        if self.show_machine_chats() {
            body = body.push(scrollable(self.machine_chats()).height(Fill));
        } else if no_sessions {
            body = body.push(container(column![icon("root-folder", 20, p.ink(0.36)),
                text(tr("No sessions yet")).size(12).color(p.ink(0.54)),
                button(row![icon("add", 12, p.muted), text(tr("New project")).size(12).color(p.muted)].spacing(5).align_y(Alignment::Center))
                    .on_press(Message::Navigate(Screen::Workspaces)).padding([6, 9]).style(quiet_button),
            ].spacing(8).align_x(Alignment::Center)).center_x(Fill).center_y(Fill).height(Fill));
        } else {
            body = body.push(container(search).padding([6, 18])).push(container(pinned).padding([4, 10])).push(Space::new().height(8))
                .push(container(sessions_header).padding([0, 10]));
            if self.session_filter_menu {
                let current = self.archive_filter;
                let show = |name: &'static str, label: &'static str, filter: ArchiveFilter| {
                    menu_action(if current == filter { "check" } else { name }, label, Message::ArchiveFilter(filter), p)
                };
                let mut menu = column![
                    container(text(tr("Show")).size(11).color(p.muted)).padding([4, 8]),
                    show("circle-filled", tr("Active sessions"), ArchiveFilter::Active),
                    show("archive", tr("Archived sessions"), ArchiveFilter::Archived),
                    show("list-unordered", tr("All sessions"), ArchiveFilter::All),
                    container(text(tr("Order by")).size(11).color(p.muted)).padding([4, 8]),
                ].spacing(1);
                for order in session_order::SessionOrder::ALL {
                    let icon = if order == self.session_order { "check" } else { order.icon() };
                    menu = menu.push(menu_action(icon, order.label(), Message::SessionOrder(order), p));
                }
                body = body.push(container(menu).padding([3, 10]));
            }
            // Cron jobs sit at the bottom of the list, as in the redesign; hidden while searching.
            let chats = if self.search.trim().is_empty() && self.has_local_jobs() { chats.push(self.cron_section()) } else { chats };
            body = body.push(scrollable(container(chats).padding([0, 10])).height(Fill));
        }
        container(body.push(container(rail).padding([2, 12]))).width(SIDEBAR_WIDTH).height(Fill).style(move |_| panel(p.sidebar, 0.0, None)).into()
    }

    fn session_row<'a>(&self, summary: &'a SessionSummary) -> Element<'a, Message> {
        let p = palette(self.dark);
        let selected = self.current.as_ref().is_some_and(|current| current.id == summary.id) && self.screen == Screen::Chat;
        let mut chat = button(row![icon(if summary.pinned { "pinned" } else { "circle-filled" }, if summary.pinned { 11 } else { 5 }, if selected { p.accent } else { p.muted }),
            text(short(&summary.title, 28)).size(13), Space::new().width(Fill)].spacing(8).align_y(Alignment::Center))
            .height(27).padding([0, 8]).width(Fill).style(move |theme, status| nav_button(theme, status, selected));
        if !self.running || selected { chat = chat.on_press(Message::SelectChat(summary.id.clone())); }
        let mut row = column![mouse_area(chat).on_right_press(Message::SessionMenu(summary.id.clone()))];
        if self.session_menu.as_ref() == Some(&summary.id) {
            let mut menu = column![
                menu_action("pinned", if summary.pinned { tr("Unpin") } else { tr("Pin") }, Message::TogglePin(summary.id.clone()), p),
                menu_action("edit", tr("Rename"), Message::RenameFor(summary.id.clone()), p),
                menu_action("multiple-windows", tr("Open in new window"), Message::OpenInWindow(summary.id.clone()), p),
            ].spacing(1);
            if self.connections.config.mode == connections::Mode::Local {
                menu = menu.push(menu_action("archive", if summary.archived { tr("Unarchive") } else { tr("Archive") }, Message::ArchiveSession(summary.id.clone(), !summary.archived), p));
            }
            row = row.push(container(menu).padding(5).width(Fill).style(move |_| panel(p.background, 5.0, Some(p.border))));
        }
        row.into()
    }

    fn nav<'a>(&self, glyph: &'a str, label: &'a str, screen: Screen) -> Element<'a, Message> {
        let p = palette(self.dark); let selected = self.screen == screen;
        button(row![icon(glyph, 16, p.muted), text(label).size(13)].spacing(8).align_y(Alignment::Center)).on_press(Message::Navigate(screen))
            .height(28).padding([0, 8]).width(Fill).style(move |theme, status| nav_button(theme, status, selected)).into()
    }

    fn header(&self, overlay: bool) -> Element<'_, Message> {
        let p = palette(self.dark);
        let mut tab_menu_target: Option<(String, usize)> = None;
        let title:Element<'_,Message>=if self.screen==Screen::Tools {Space::new().width(Fill).into()}
        else if let Some(rename)=&self.rename {
            row![crate::wayland::ime_input(text_input(tr("Session title"),rename).on_input(Message::RenameChanged).on_submit(Message::RenameSave).width(180)),button(tr("Save")).on_press(Message::RenameSave)].into()
        }else{
            let mut strip=row![].align_y(Alignment::Center);
            for tab in &self.tabs.entries {
                let active=self.tabs.active.as_ref()==Some(&tab.id);
                let label=spaced(&if tab.draft{tr("NEW SESSION").to_owned()}else{short(&tab.title,19).to_uppercase()});
                // Pressing selects the tab and starts a drag; ⌘-press closes it.
                let label=mouse_area(container(row![tab_dot(active, p), text(label).size(11).font(medium()).color(if active{p.foreground}else{p.muted})].spacing(6).align_y(Alignment::Center))
                    .width(Fill).height(30).padding([0,5]).align_y(Alignment::Center)).on_press(Message::Tab(tabs::Action::Press(tab.id.clone())));
                let mut line=row![label].height(30).align_y(Alignment::Center);
                if self.tabs.entries.len()>1 {line=line.push(icon_button("close",tr("Close tab"),Message::Tab(tabs::Action::Close(tab.id.clone())),p));}
                let underline=container(Space::new().width(Fill).height(2)).style(move |_|panel(if active{p.accent}else{p.background},0.,None));
                strip=strip.push(mouse_area(container(column![line,underline]).width(tabs::tab_width(tab)))
                    .on_right_press(Message::Tab(tabs::Action::Menu(tab.id.clone())))
                    .on_enter(Message::Tab(tabs::Action::Hover(Some(tab.id.clone()))))
                    .on_exit(Message::Tab(tabs::Action::Hover(None))));
            }
            let visible=self.tabs.entries.iter().map(tabs::tab_width).sum::<f32>().clamp(112.,640.);
            let tabs_row=row![scrollable(strip).id("mercury-session-tabs")
                .direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(1)))
                .on_scroll(|viewport| Message::Tab(tabs::Action::Scroll(viewport.absolute_offset().x)))
                .width(visible),
                icon_button("add",tr("New session"),Message::NewChat,p)].align_y(Alignment::Center);
            tab_menu_target = self.tabs.menu.as_ref().and_then(|id|self.tabs.entries.iter().position(|tab|&tab.id==id).map(|index|(id.clone(),index)));
            tabs_row.into()
        };
        let mut controls = row![].spacing(0).align_y(Alignment::Center);
        if !overlay {
            if !self.sidebar_open { controls = controls.push(icon_button("layout-sidebar-left", tr("Show sidebar"), Message::ToggleSidebar, p)); }
            controls = controls.push(icon_button("settings-gear", tr("Settings"), Message::Navigate(Screen::Provider), p))
                .push(icon_button("layout", tr("Layout"), Message::ToggleLayout, p))
                .push(icon_button("arrow-swap", tr("Flip panes"), Message::FlipPanes, p))
                .push(icon_button("layout-sidebar-right", tr("Files"), Message::Navigate(Screen::Files), p))
                .push(icon_button(
                    "comment-discussion",
                    shortcut_tooltip(tr("Enter HUD mode"), self.shortcuts.shortcut_label(shortcuts::Action::Hud)),
                    Message::Hud(super::hud::Action::Toggle),
                    p,
                ));
        }
        let top = super::window_frame::drag_area(container(row![title, Space::new().width(Fill), controls, Space::new().width(super::window_frame::CLASSIC_HEADER_END)].align_y(Alignment::Center))
            .padding([0.0, tabs::HEADER_PADDING_X]).height(34).width(Fill));
        if let Some((menu_id, menu_index)) = tab_menu_target {
            let offset = tabs::tab_offset(&self.tabs.entries, menu_index);
            column![top, session_tab_menu(&self.tabs, menu_id, menu_index, offset, false, p)].into()
        } else {
            top.into()
        }
    }

    fn right_sidebar(&self, pane: RightPane) -> Element<'_, Message> {
        let p = palette(self.dark);
        let content = match pane { RightPane::Files => self.files.view().map(Message::Files), RightPane::Review => self.git.view().map(Message::Git), RightPane::Terminal => self.terminal.view(self.shortcuts.bindings(), self.shortcuts.is_capturing()).map(Message::Terminal) };
        container(column![Space::new().height(34), content].height(Fill)).width(237).height(Fill).style(move |_| panel(p.sidebar, 0.0, None)).into()
    }

    pub(super) fn statusbar(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        if !self.statusbar.preferences.visible { return Space::new().height(0).width(Fill).into(); }
        let sb = &self.statusbar;
        let backend_ready = self.library.is_some() && self.chat.ready;
        // Left: command center, backend health, workspace, agents, scheduled jobs.
        let command = tooltip(button(container(icon("terminal", 12, p.muted)).center_x(Fill).center_y(Fill))
                .on_press(Message::Navigate(Screen::CommandCenter)).padding(0).width(28).height(20)
                .style(move |t, s| bar_button(t, s, self.screen == Screen::CommandCenter)),
            text(tr("Open Command Center")).size(11), tooltip::Position::Top);
        let mut left = row![command].spacing(2).height(20).align_y(Alignment::Center);
        if sb.shows("gateway-health") {
            left = left.push(bar_item(if backend_ready { "pulse" } else { "warning" }, if backend_ready { tr("Backend ready") } else { tr("Backend unavailable") }.into(), tr("Backend"), Message::Statusbar(statusbar::Action::Backend), false, p));
        }
        if sb.shows("workspace-cwd") && let Some((label, cwd)) = self.statusbar_workspace() {
            left = left.push(bar_item("folder-opened", label, &cwd, Message::Navigate(Screen::Workspaces), false, p));
        }
        if sb.shows("agents") { left = left.push(bar_item("robot", tr("Agents").into(), tr("Open agents"), Message::Navigate(Screen::Agents), self.screen == Screen::Agents, p)); }
        if sb.shows("cron") { left = left.push(bar_item("watch", tr("Scheduled").into(), tr("Scheduled jobs"), Message::Navigate(Screen::Cron), self.screen == Screen::Cron, p)); }
        // Right: live turn metrics, resources, approval mode, terminal, version.
        let mut right = row![].spacing(2).height(20).align_y(Alignment::Center);
        if sb.shows("running-timer") && let Some(started) = sb.turn_started {
            right = right.push(bar_item("loading", crate::tr_format!("Running {}", "运行中 {}", "執行中 {}", statusbar::duration(started)), tr("Turn running"), Message::Statusbar(statusbar::Action::Close), false, p));
        }
        if sb.shows("context-usage") {
            let used = self.context_parts().iter().map(|(_, tokens)| tokens).sum::<u64>();
            let label = match self.context_window() {
                Some(window) => format!("{} / {} · {}%", statusbar::tokens(used), statusbar::tokens(window), (used * 100 / window).min(100)),
                _ if used > 0 => statusbar::tokens(used),
                _ => "—".into(),
            };
            right = right.push(bar_item("layout", label, tr("Context usage"), Message::Statusbar(statusbar::Action::Context), sb.menu == Some(statusbar::Menu::Context), p));
        }
        if sb.shows("cache-hit-rate") {
            let cache = sb.cache;
            right = right.push(bar_item("layers", cache.label(), cache.tooltip(), Message::Statusbar(statusbar::Action::Close), false, p));
        }
        if sb.shows("tokens-per-second") {
            let label = sb.tokens_per_second.map_or("—".into(), |tps| crate::tr_format!("{tps:.0} tok/s", "{tps:.0} 词元/秒", "{tps:.0} 詞元/秒"));
            right = right.push(bar_item("zap", label, tr("Output speed of the latest reply (estimated)"), Message::Statusbar(statusbar::Action::Close), false, p));
        }
        if sb.shows("session-timer") && let Some(opened) = sb.opened {
            right = right.push(bar_item("watch", crate::tr_format!("Focused {}", "已专注 {}", "已專注 {}", statusbar::duration(opened)), tr("Time since this window opened"), Message::Statusbar(statusbar::Action::Close), false, p));
        }
        if sb.shows("system-resources") {
            let label = sb.memory.map_or("RAM —".into(), |(used, total)| format!("RAM {}/{}", statusbar::gigabytes(used), statusbar::gigabytes(total)));
            right = right.push(bar_item("pulse", label, tr("System resources"), Message::Statusbar(statusbar::Action::Resources), sb.menu == Some(statusbar::Menu::Resources), p));
        }
        if sb.shows("approval-mode") {
            let label = self.approval_label();
            right = right.push(bar_item("zap", label.into(), tr("Approval mode"), Message::Statusbar(statusbar::Action::Approval), self.approval_highlighted(), p));
        }
        if sb.shows("terminal") && self.screen == Screen::Chat {
            right = right.push(bar_item("terminal", String::new(), tr("Show terminal"), Message::Navigate(Screen::Terminal), false, p));
        }
        if let Some((label, title)) = statusbar::build_label() {
            right = right.push(bar_item("hash", label, &title, Message::Navigate(Screen::About), false, p));
        }
        let bar = container(row![left, Space::new().width(Fill), right].height(20).align_y(Alignment::Center))
            .height(20).padding([0, 4]).width(Fill).style(move |_| if self.artwork.is_some() { container::Style::default() } else { panel(p.sidebar, 0.0, None) });
        mouse_area(bar).on_right_press(Message::Statusbar(statusbar::Action::Customize)).into()
    }

    /// The provider settings the composer describes: a remote chat runs the gateway session's own
    /// model, not the one selected for this computer.
    pub(super) fn composer_config(&self) -> std::borrow::Cow<'_, Config> {
        if let Some(channel) = self.channel_model() {
            return std::borrow::Cow::Owned(Config {
                model: channel.model.clone(),
                kind: channel.provider_kind.unwrap_or(self.config.kind),
                ..self.config.clone()
            });
        }
        match self.chat.remote_model.as_ref().filter(|_| self.chat.is_remote()) {
            Some(model) => std::borrow::Cow::Owned(Config {
                model: model.clone(),
                kind: self.chat.remote_provider_kind.unwrap_or(self.config.kind),
                ..self.config.clone()
            }),
            None => std::borrow::Cow::Borrowed(&self.config),
        }
    }

    /// The channel route's own model, when the messaging chat this window opened overrides
    /// the profile default. A local chat has no channel route to describe.
    pub(super) fn channel_model(&self) -> Option<&chat_view::ChannelModel> {
        self.chat.remote_channel.as_ref().filter(|_| self.chat.is_remote())
    }

    pub(super) fn composer_options(&self) -> &mercury_engine::models::GenerationOptions {
        if self.chat.is_remote() { &self.chat.remote_options } else { &self.models.options }
    }

    pub(super) fn composer_model(&self) -> Option<std::borrow::Cow<'_, mercury_engine::models::Model>> {
        let config = self.composer_config();
        // A channel route's model is looked up in the group it was picked under, and an
        // ungrouped pick stays ungrouped: the gateway cleared the group, so borrowing this
        // window's group would hand the route capabilities it was not picked for. Only a chat
        // with no channel route reads the profile's group.
        let group = match self.channel_model() {
            Some(channel) => channel.group.as_deref(),
            None => self.composer_options().provider_group.as_deref(),
        };
        self.models.model_for_group(&config.model, group)
    }

    pub(super) fn context_window(&self) -> Option<u64> {
        self.composer_model().and_then(|model| model.context_length).filter(|window| *window > 0)
    }

    /// Whether Send has something to send: text, or a finished attachment, which the gateway
    /// accepts with an empty prompt.
    pub(super) fn composer_has_payload(&self) -> bool {
        !self.composer.text().trim().is_empty() || !self.draft_files.files.is_empty()
    }

    /// Estimate retained context, including expanded references and attachments, after compaction.
    pub(super) fn context_parts(&self) -> [(&'static str, u64); 4] {
        let (mut yours, mut replies, mut tools) = (0usize, 0usize, 0usize);
        let mut attachments = 0usize;
        let (through, summary) = self.history.active_summary().map_or((0, 0), |summary| (summary.through, summary.text.len()));
        for turn in &self.history.turns[through..] {
            yours += turn.prompt.len() + turn.context.len();
            attachments += turn.attachments.iter().map(mercury_engine::Attachment::estimated_tokens).sum::<usize>();
            for entry in &turn.entries {
                match entry { Entry::User { text } => yours += text.len(), Entry::Assistant { text, .. } => replies += text.len(), Entry::Tool { result, .. } => tools += result.len() }
            }
        }
        [("Your messages", (yours / 4 + attachments) as u64), ("Replies", replies as u64 / 4), ("Tool results", tools as u64 / 4), ("Summary", summary as u64 / 4)]
    }

    /// The plan's own limit, under the context window it is easily confused with.
    pub(super) fn plan_allowance(&self) -> Option<Element<'_, Message>> {
        use statusbar::plan_allowance::{Action, lines};
        if !self.has_plan() { return None; }
        let p = palette(self.dark);
        let (state, local) = (&self.statusbar.allowance, !self.chat.is_remote());
        let link = |label: &'static str, message| button(text(label).size(11)).padding([4, 8]).style(button::text).on_press_maybe(message);
        let check = (!state.loading()).then_some(Message::Statusbar(statusbar::Action::Allowance(Action::Check)));
        let fallback = state.limited().then(|| link(tr("Review fallback models"), Some(Message::SettingsView(settings::View::Models))));
        let actions = local.then(|| row![link(if state.loading() { tr("Loading…") } else { tr("Refresh") }, check), fallback].spacing(4));
        let head = row![text(tr("Plan allowance")).size(12), Space::new().width(Fill), text(if local { state.plan() } else { "" }).size(11).color(p.muted)];
        let body = column![rule::horizontal(1), head.align_y(Alignment::Center)].spacing(8);
        let body = lines(state, local, chrono::Utc::now()).into_iter().fold(body, |body, line| body.push(text(line).size(11).color(p.muted)));
        Some(body.push(actions).into())
    }

    pub(super) fn statusbar_popup(&self, menu: statusbar::Menu) -> Element<'_, Message> {
        let p = palette(self.dark);
        let mut content = column![].spacing(2);
        let heading = |label: &'static str| container(text(label).size(11).font(medium()).color(p.muted)).padding([5, 8]);
        match menu {
            statusbar::Menu::Backend => {
                let route_origin = match self.chat.backend_route() {
                    Some(remote::Route::Remote { origin, .. }) => Some(origin.as_str()),
                    _ => None,
                };
                let (label, detail) = match self.connections.config.mode {
                    connections::Mode::Ssh => (tr("SSH Rust backend"), self.connections.config.ssh.host.trim()),
                    connections::Mode::Cloud => (tr("Hermes Cloud backend"), self.connections.config.url.trim()),
                    connections::Mode::Remote => (tr("Remote Rust backend"), route_origin.unwrap_or_else(|| self.connections.config.url.trim())),
                    connections::Mode::Local => match route_origin {
                        Some(origin) => (tr("Remote Rust backend"), origin),
                        None => (tr("Local Rust backend"), ""),
                    },
                };
                content = content.push(heading(tr("Backend"))).push(rule::horizontal(1)).push(container(row![text(label).size(12), Space::new().width(Fill),
                        text(if self.chat.ready { tr("Ready") } else { tr("Unavailable") }).size(12).color(p.muted)].spacing(10)).padding(8));
                if !detail.is_empty() {
                    content = content.push(container(text(detail).size(11).color(p.muted)).padding(Padding { top: 0.0, right: 8.0, bottom: 6.0, left: 8.0 }));
                }
                content = content.push(menu_action("settings-gear", tr("Provider settings"), Message::SettingsView(settings::View::Models), p))
                    .push(menu_action("folder", tr("Change workspace"), Message::Navigate(Screen::Workspaces), p));
            }
            statusbar::Menu::Approval => {
                let current = self.approval_mode();
                let reason = self.approval_unavailable();
                content = content.push(heading(tr("Approval mode"))).push(rule::horizontal(1));
                if let Some(reason) = reason {
                    content = content.push(text(reason).size(11).color(p.muted));
                }
                for (value, label, description) in statusbar::APPROVAL_MODES {
                    let selected = current == value;
                    content = content.push(button(row![
                        container(if selected { icon("circle-filled", 7, p.foreground) } else { text("") }).width(14).center_x(14).padding(iced::Padding { top: 4.0, ..Default::default() }),
                        column![text(tr(label)).size(12), text(tr(description)).size(11).color(p.muted)].spacing(2)].spacing(6).align_y(Alignment::Start))
                        .on_press_maybe(reason.is_none().then_some(Message::Statusbar(statusbar::Action::SetApproval(value)))).padding([6, 8]).width(Fill)
                        .style(move |t, s| bar_button(t, s, false)));
                }
            }
            statusbar::Menu::Context => {
                let parts = self.context_parts();
                let used: u64 = parts.iter().map(|(_, tokens)| tokens).sum();
                let window = self.context_window();
                let percent = window.map(|w| (used * 100 / w).min(100));
                let colors = [Color::from_rgb8(0x60, 0x8b, 0xf6), Color::from_rgb8(0x2f, 0xb3, 0x80), Color::from_rgb8(0xe0, 0x9b, 0x3d), Color::from_rgb8(0x9b, 0x7b, 0xd8)];
                let mut bar = row![].height(6).width(Fill);
                let total = used.max(1);
                for ((_, tokens), color) in parts.iter().zip(colors) {
                    if *tokens == 0 { continue; }
                    let share = ((*tokens * 1000 / total) as u16).max(1);
                    bar = bar.push(container(Space::new().height(6)).width(iced::Length::FillPortion(share)).style(move |_| panel(color, 0.0, None)));
                }
                if let (Some(w), true) = (window, used > 0) {
                    let free = ((w - used.min(w)) * 1000 / total).min(u16::MAX as u64) as u16;
                    if free > 0 { bar = bar.push(Space::new().width(iced::Length::FillPortion(free))); }
                }
                let mut panel_body = column![
                    row![text(tr("Context")).size(12).font(medium()), Space::new().width(Fill),
                        text(crate::tr_format!("~{} / {} tokens", "约 {} / {} 词元", "約 {} / {} 詞元", statusbar::tokens(used), window.map_or("—".into(), statusbar::tokens))).size(11).color(p.muted)].align_y(Alignment::Center),
                    text(percent.map_or(tr("Context window unknown for this model").into(), |pc| crate::tr_format!("~{pc}% full", "已用约 {pc}%", "已用約 {pc}%"))).size(11),
                    container(bar).width(Fill).height(6).clip(true).style(move |_| panel(p.border, 3.0, None)),
                ].spacing(10);
                for ((label, tokens), color) in parts.iter().zip(colors) {
                    if *label == "Summary" && *tokens == 0 { continue; }
                    panel_body = panel_body.push(row![container(Space::new().width(8).height(8)).style(move |_| panel(color, 2.0, None)),
                        text(tr(label)).size(12).color(p.muted).width(Fill), text(format!("~{}", statusbar::tokens(*tokens))).size(12)].spacing(8).align_y(Alignment::Center));
                }
                if used == 0 { panel_body = panel_body.push(text(tr("Nothing in this conversation yet.")).size(11).color(p.muted)); }
                panel_body = panel_body.push(rule::horizontal(1))
                    .push(text(if self.running { tr("Compacting waits until this reply finishes.") } else { tr("Summarise earlier turns to free up room.") }).size(11).color(p.muted))
                    .push(button(row![icon("layers", 12, p.foreground), text(tr("Compact conversation")).size(12)].spacing(6).align_y(Alignment::Center))
                        .on_press_maybe((!self.running && used > 0).then_some(Message::Statusbar(statusbar::Action::Compact))).padding([5, 8]).width(Fill)
                        .style(move |t, s| bar_button(t, s, false)))
                    .push(self.plan_allowance());
                content = content.push(container(panel_body).padding(8));
            }
            statusbar::Menu::Resources => {
                let meter = |label: &'static str, value: String, percent: Option<f32>| {
                    let mut block = column![row![text(label).size(12).color(p.muted).width(Fill), text(value).size(12)].align_y(Alignment::Center)].spacing(4);
                    if let Some(percent) = percent {
                        let filled = ((percent.clamp(1.0, 100.0)) * 10.0) as u16;
                        block = block.push(container(row![container(Space::new().height(6)).width(iced::Length::FillPortion(filled)).style(move |_| panel(p.accent, 3.0, None)),
                            Space::new().width(iced::Length::FillPortion(1000 - filled.min(999)))]).height(6).width(Fill).style(move |_| panel(p.border, 3.0, None)));
                    }
                    block
                };
                let (value, percent) = self.statusbar.memory.map_or(("—".to_owned(), None), |(used, total)|
                    (format!("{} / {}", statusbar::gigabytes(used), statusbar::gigabytes(total)), (total > 0).then(|| used as f32 * 100.0 / total as f32)));
                let mut rows = column![text(tr("System resources")).size(12).font(medium()), meter(crate::i18n::language().select("Memory", "内存", "記憶體"), value, percent)].spacing(10);
                match self.statusbar.gpu {
                    Some(gpu) => {
                        rows = rows.push(meter("GPU", format!("{}%", gpu.percent), Some(gpu.percent as f32)));
                        let vram = match gpu.memory_total {
                            Some(total) if total > 0 => meter("VRAM", format!("{:.1} GB / {:.1} GB", gpu.memory_used as f64 / (1u64 << 30) as f64, total as f64 / (1u64 << 30) as f64), Some(gpu.memory_used as f32 * 100.0 / total as f32)),
                            _ => meter(tr("GPU memory"), format!("{:.1} GB", gpu.memory_used as f64 / (1u64 << 30) as f64), None),
                        };
                        rows = rows.push(vram);
                    }
                    None => rows = rows.push(meter("GPU", "—".into(), None)),
                }
                content = content.push(container(column![rows,
                    text(tr("Sampled every few seconds while the status bar shows it.")).size(11).color(p.muted)].spacing(10)).padding(8));
            }
            statusbar::Menu::Customize => {
                content = content.push(heading(tr("Customize status bar"))).push(rule::horizontal(1));
                for (id, label) in statusbar::ITEMS {
                    let on = self.statusbar.shows(id);
                    content = content.push(button(row![container(if on { icon("check", 12, p.foreground) } else { text("") }).width(16), text(tr(label)).size(12)].spacing(6).align_y(Alignment::Center))
                        .on_press(Message::Statusbar(statusbar::Action::ToggleItem(id))).padding([5, 8]).width(Fill).style(move |t, s| bar_button(t, s, false)));
                }
                content = content.push(rule::horizontal(1)).push(menu_action("refresh", tr("Reset to default"), Message::Statusbar(statusbar::Action::Reset), p))
                    .push(menu_action("eye-closed", tr("Hide status bar"), Message::Statusbar(statusbar::Action::ToggleVisible), p));
            }
        }
        let width = if menu == statusbar::Menu::Customize { 208 } else { 288 };
        container(content).padding(4).width(width).style(move |_| panel(p.card, 6.0, Some(p.border))).into()
    }

    pub(super) fn workspace_repair_bar(&self) -> Option<Element<'_, Message>> {
        use super::chat_view::listing::{recovery::Event, workspace};
        let state = self.workspace_repair()?;
        let epoch = state.epoch();
        let p = palette(self.dark);
        let remote = self.chat.is_remote();
        let enabled = self.can_repair(epoch);
        let title = if remote {
            tr("Chat folder missing on the selected gateway")
        } else {
            tr("Chat folder missing on this computer")
        };
        let mut body = column![
            text(title).size(14).font(medium()),
            text(&state.missing).size(12).color(p.muted),
        ].spacing(6);
        if !state.choices.is_empty() {
            let mut choices = column![].spacing(2);
            for (name, path) in &state.choices {
                choices = choices.push(button(text(format!("{name}  ·  {path}")).size(12))
                    .style(quiet_button).width(Fill)
                    .on_press_maybe(enabled.then(|| workspace(Event::Path(epoch, path.clone())))));
            }
            body = body.push(container(scrollable(choices)).max_height(96));
        }
        let mut path = text_input(tr("Destination folder on the chat’s machine"), &state.path)
            .id(REPAIR_INPUT).size(13).padding(8).style(field_input);
        if enabled { path = path.on_input(move |value| workspace(Event::Path(epoch, value))); }
        let mut actions = row![path].spacing(6).align_y(Alignment::Center);
        if !remote {
            actions = actions.push(button(text(tr("Browse…")).size(12)).style(outline_button)
                .on_press_maybe(enabled.then(|| workspace(Event::Browse(epoch)))));
        }
        let apply = button(text(tr("Move chat")).size(12)).style(primary_button)
            .on_press_maybe((enabled && !state.path.trim().is_empty()).then(|| workspace(Event::Move(epoch))));
        // Refreshing the suggested folders must not replace the editable path.
        let content = column![body, actions.push(apply)].spacing(6);
        Some(container(content).padding(12).width(Fill)
            .style(move |_| panel(p.card, 8.0, Some(p.border))).into())
    }

    fn chat(&self) -> Element<'_, Message> {
        // Iced keeps focus and input method state by child position. Give notices and
        // controls stable slots so inserting a row never replaces the editor or transcript.
        let banner = column![].extend(self.banner.as_ref().map(|banner| self.banner_view(banner)));
        let notices = column![banner].extend(self.workspace_repair_bar());
        #[cfg(feature = "onboarding-guide")]
        let notices = notices.extend(onboarding::guide_panel(self));
        let mut stage = column![notices].height(Fill);
        let portal = self.artwork.is_some();
        // The redesign's new chat is the composer alone, centred on the artwork.
        let fresh = self.history.turns.is_empty() && !self.running;
        if !(portal && fresh) { stage = stage.push(if self.history.turns.is_empty() { welcome::view(self) } else { self.transcript(false) }); }
        else { stage = stage.push(Space::new().height(Fill)); }
        let mut content = column![];
        if self.attach_menu {
            let p = palette(self.dark);
            content = content.push(container(column![
                menu_action("files", tr("Attach file…"), Message::Attachment(attachments::Action::Choose), p),
                menu_action("folder", tr("Folders"), Message::Navigate(Screen::Workspaces), p),
                menu_action("files", tr("Files"), Message::Navigate(Screen::Files), p),
                menu_action("symbol-misc", tr("Skills & Tools"), Message::Navigate(Screen::Tools), p),
            ].spacing(3)).padding(6).width(180).style(move |_| panel(p.background, 8.0, Some(p.border))));
        }
        if !self.follow_stream && self.running {
            content = content.push(container(button(icon("arrow-down", 14, palette(self.dark).muted)).on_press(Message::HistoryPage(self.run_id, Direction::Latest)).padding(6).style(quiet_button)).center_x(Fill));
        }
        if !self.draft_files.files.is_empty() || self.draft_files.pending>0 {
            content=content.push(container(self.draft_files.view().map(Message::Attachment)).padding([2,16]));
        }
        if let Some((scope, hits)) = &self.archive_results
            && self.archive_scope().as_ref() == Some(scope)
        {
            let p = palette(self.dark);
            let mut results = column![].spacing(10);
            for (rel, excerpt) in hits {
                results = results.push(column![text(rel).size(12).font(medium()), text(excerpt).size(12)].spacing(3));
            }
            content = content.push(container(column![
                row![text(tr("Archive results")).size(13).font(medium()), Space::new().width(Fill),
                    icon_button("close", tr("Dismiss results"), Message::DismissArchiveResults, p)].align_y(Alignment::Center),
                scrollable(results).height(iced::Length::Shrink).width(Fill),
            ].spacing(8)).padding([8, 20]).max_height(230).width(Fill).style(move |_| panel(p.background, 0.0, Some(p.border))));
        }
        if portal {
            let width = if fresh { portal_shell::COMPOSER_WIDTH } else { portal_shell::CONVERSATION_WIDTH };
            if fresh {
                match super::starter::greeting(self) {
                    Some(greeting) => content = content.push(greeting),
                    // An opened chat whose transcript has not landed yet says so instead of
                    // drawing the welcome screen over it.
                    None if self.current.is_some() && !self.fresh_draft && !self.chat.ready =>
                        content = content.push(container(text(tr("Opening conversation…")).size(13)
                            .color(palette(self.dark).muted)).id(accessibility::OPENING).center_x(Fill)),
                    None => {}
                }
            }
            stage = stage.push(content).push(container(container(self.composer_view()).max_width(width + 32.0)).center_x(Fill));
            if fresh && let Some(ideas) = super::starter::ideas_view(self) { stage = stage.push(ideas); }
            if fresh { stage = stage.push(Space::new().height(iced::Length::FillPortion(1))); }
            return stage.into();
        }
        stage.push(content).push(self.composer_view()).into()
    }

    pub(super) fn banner_view<'a>(&self, banner: &'a Banner) -> Element<'a, Message> {
        let p = palette(self.dark);
        let mut actions = row![text(&banner.text).size(12).color(p.notice_ink(banner.error)).width(Fill)];
        if let Some(undo) = crate::archive_undo::available(self) {
            actions = actions.push(button(text(tr("Undo")).size(12))
                .on_press(Message::UndoArchive(undo.token.clone())).style(quiet_button));
        }
        container(actions.push(icon_button("close", tr("Dismiss"), Message::Dismiss, p))
            .spacing(10).align_y(Alignment::Center)).id(accessibility::STATUS).padding([8, 20]).width(Fill)
            .style(move |_| panel(p.background, 0.0, Some(p.border))).into()
    }

    /// The one notice a previous unexpected exit left. It sits above every screen, apart from
    /// the generic banner, so a startup error and the notice can show together.
    fn recovery_notice_view<'a>(&self, notice: &'a str) -> Element<'a, Message> {
        let p = palette(self.dark);
        container(row![text(notice).size(12).color(p.notice_ink(false)).width(Fill),
            icon_button("close", tr("Dismiss"), Message::DismissRecovery, p)]
            .spacing(10).align_y(Alignment::Center)).id(accessibility::RECOVERY).padding([8, 20]).width(Fill)
            .style(move |_| panel(p.background, 0.0, Some(p.border))).into()
    }

    /// HUD mode: a drag strip, the composer on top, the transcript hanging below.
    pub(super) fn hud_view(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let title = self.current.as_ref().map_or(tr("New chat").to_owned(), |c| c.title.clone());
        let strip = mouse_area(container(row![Space::new().width(10), icon("comment-discussion", 12, p.muted), text(short(&title, 48)).size(11).color(p.muted),
            Space::new().width(Fill),
            icon_button(
                "screen-normal",
                shortcut_tooltip(tr("Leave HUD mode"), self.shortcuts.shortcut_label(shortcuts::Action::Hud)),
                Message::Hud(super::hud::Action::Toggle),
                p,
            )]
            .spacing(6).align_y(Alignment::Center)).padding([0, 8]).height(30).width(Fill)).on_press(Message::Hud(super::hud::Action::Drag));
        let top = column![strip].spacing(4).extend(self.banner.as_ref().map(|banner| self.banner_view(banner)));
        let mut band = column![top, container(self.composer_view()).padding([0, 10])].spacing(4);
        // The composer's + menu opens under it, as the main window's opens above it.
        if self.attach_menu {
            band = band.push(container(container(column![
                menu_action("files", tr("Attach file…"), Message::Attachment(attachments::Action::Choose), p),
                menu_action("folder", tr("Folders"), Message::Navigate(Screen::Workspaces), p),
                menu_action("files", tr("Files"), Message::Navigate(Screen::Files), p),
                menu_action("symbol-misc", tr("Skills & Tools"), Message::Navigate(Screen::Tools), p),
            ].spacing(3)).padding(6).width(180).style(move |_| panel(p.background, 8.0, Some(p.border)))).padding([0, 10]));
        }
        if !self.draft_files.files.is_empty() || self.draft_files.pending > 0 {
            band = band.push(container(self.draft_files.view().map(Message::Attachment)).padding([2, 10]));
        }
        for approval in &self.approvals { band = band.push(container(self.approval_view(approval)).padding([0, 10])); }
        if !self.history.turns.is_empty() || self.running { band = band.push(container(self.transcript(true)).height(Fill)); }
        // Over the native frost the band is a uniform tint, not a slab (Electron's glass rule).
        let tint = if super::hud_native::FADES { Color { a: 0.78, ..p.background } } else { p.background };
        let band = container(band.padding(iced::Padding { bottom: 8.0, ..Default::default() })).width(Fill).height(Fill)
            .style(move |_| panel(tint, 12.0, Some(p.border)));
        // The composer's pickers live in this window while the HUD is up (the app window is hidden).
        let mut layers = stack![band];
        if self.commands.is_open() { layers = layers.push(self.commands.view(self.dark, self.artwork.is_some()).map(Message::Commands)); }
        if self.models.picker {
            layers = layers.push(container(Space::new().width(Fill).height(Fill)).style(|_| container::Style { background: Some(Color { a: 0.22, ..Color::BLACK }.into()), border: iced::Border { radius: 12.0.into(), ..Default::default() }, ..Default::default() }))
                .push(container(models::picker(self)).width(Fill).height(Fill).center_x(Fill).padding(10));
        }
        if let Some(anchor) = self.reasoning.anchor { layers = layers.push(reasoning::overlay(self, anchor, true)); }
        layers.width(Fill).height(Fill).into()
    }

    fn append_routine_status<'a>(&self, mut messages: widget::Column<'a, Message>, p: Palette) -> widget::Column<'a, Message> {
        // A routine's chat shows its run live while the scheduler executes it; the finished turn replaces this.
        if let (Some(current), Some(library)) = (&self.current, &self.library) && current.title.starts_with("Routine · ")
            && let Some(job) = super::routine_chats::job_of(library, &current.id) && let Some(secs) = self.scheduled.live(&job) {
            let status = crate::tr_format!("Running now · {}:{:02}", "运行中 · {}:{:02}", "執行中 · {}:{:02}", secs / 60, secs % 60);
            messages = messages.push(container(row![icon("watch", 12, p.accent), text(status).size(11).font(medium()).color(p.accent)].spacing(6).align_y(Alignment::Center)).padding([0, 12]));
        }
        messages
    }

    fn history_button(&self, direction: Direction, label: &'static str) -> Element<'_, Message> {
        container(button(text(label).size(12)).style(quiet_button).padding([6, 12])
            .on_press(Message::HistoryPage(self.run_id, direction))).center_x(Fill).into()
    }

    fn transcript(&self, hud: bool) -> Element<'_, Message> {
        let portal = self.artwork.is_some();
        let p = palette(self.dark);
        let imported = self.current.as_ref().is_some_and(|s| matches!(s.source, mercury_library::SessionSource::Upstream { .. }));
        let mut messages = column![].spacing(18).padding([20, 24]);
        if imported { messages = messages.push(text(tr("Imported session · Historical tool records do not establish approval in this app.")).size(11).color(p.muted)); }
        let visible_turns = self.visible_turns();
        if visible_turns.start > 0 {
            messages = messages.push(self.history_button(Direction::Earlier, tr("Show earlier messages")));
        }
        let mut settings = markdown::Settings::with_text_size(appearance::chat_size(13.0), theme_for(self.dark));
        settings.style.font = appearance::font();
        settings.style.inline_code_font = Font::with_name("JetBrains Mono");
        settings.style.code_block_font = Font::with_name("JetBrains Mono");
        for turn_index in visible_turns.clone() {
            let turn = &self.history.turns[turn_index];
            let mut turn_block = column![].spacing(18).width(Fill);
            let (visible, speaker) = super::group_prompt(&turn.prompt);
            if !visible.is_empty() || !turn.attachments.is_empty() {
                let mut user_content=column![selection::plain(text(visible).size(appearance::chat_size(13.0)).line_height(1.4)).map(selection_message)].spacing(3);
                for file in &turn.attachments { user_content=user_content.push(text(&file.name).size(12).color(p.muted)); }
                let user = user_bubble(user_content.into(), portal, p);
                let mut user_block = column![mouse_area(user).on_right_press(Message::MessageMenu(self.run_id, turn_index, usize::MAX))].spacing(4);
                if self.message_menu == Some((self.run_id, turn_index, usize::MAX)) {
                    let mut menu = column![];
                    if !visible.is_empty() { menu = menu.push(menu_action("copy", tr("Copy"), Message::Copy(visible.to_owned()), p)); }
                    menu = menu.push(menu_action("arrow-up", tr("Resend"), Message::Resend(self.run_id, turn_index), p));
                    user_block = user_block.push(container(menu).padding(5).width(Fill).style(move |_| panel(p.background, 5.0, Some(p.border))));
                }
                turn_block = turn_block.push(user_block);
            }
            if let Some(name) = speaker {
                turn_block = turn_block.push(row![icon("hubot", 12, p.accent), text(name).size(12).font(medium()).color(p.accent)].spacing(6).align_y(Alignment::Center));
            }
            let mut run_open = false;
            for (entry_index, entry) in turn.entries.iter().enumerate() {
                match entry {
                    Entry::User { text: body } => {
                        turn_block = turn_block.push(user_bubble(selection::plain(text(body).size(appearance::chat_size(13.0)).line_height(1.4)).map(selection_message), portal, p));
                    }
                    Entry::Assistant { text: body, calls, .. } => {
                        let mut assistant = column![].spacing(12);
                        if let Some(thinking) = self.chat.thinking.get(&(turn_index, entry_index))
                            .filter(|thinking| !thinking.trim().is_empty())
                        {
                            let open = self.thinking_open.contains(&(turn_index, entry_index));
                            assistant = assistant.push(
                                button(row![icon("brain", 12, p.muted), text(if open { tr("Hide thinking") } else { tr("Thinking") }).size(11).color(p.muted),
                                    icon(if open { "chevron-up" } else { "chevron-down" }, 10, p.muted)]
                                    .spacing(5).align_y(Alignment::Center))
                                    .padding([2, 0]).style(quiet_button)
                                    .on_press(Message::ToggleThinking(turn_index, entry_index)));
                            if open {
                                assistant = assistant.push(container(
                                    scrollable(text(thinking.clone()).size(12).color(p.muted).line_height(1.35))
                                        .height(Length::Fixed(220.0)))
                                    .padding(Padding { top: 2.0, right: 8.0, bottom: 6.0, left: 10.0 }).width(Fill)
                                    .style(move |_| panel(p.background, 4.0, Some(p.border))));
                            }
                        }
                        if body.is_empty() && calls.is_empty() {
                            assistant = assistant.push(text(if turn.status == Status::Running { tr("Thinking…") } else { tr("No text response.") }).size(12).color(p.muted));
                        } else if let Some(Some(content)) = self.rendered.get(turn_index - visible_turns.start).and_then(|r| r.get(entry_index)) {
                            let reply = Reply::new(self.current.as_ref().map(|chat| chat.id.as_str()), turn_index, entry_index);
                            assistant = assistant.push(markdown::view_with(content.items(), settings, &reply));
                        }
                        // Completed calls are represented by the result group. Keep unanswered
                        // declarations visible while we wait for their own results.
                        let results = turn.entries[entry_index + 1..].iter()
                            .take_while(|entry| matches!(entry, Entry::Tool { .. }));
                        for call in calls.iter().filter(|call| !results.clone().any(|entry|
                            matches!(entry, Entry::Tool { id, .. } if *id == call.id))) {
                            assistant = assistant.push(row![icon("chevron-right", 11, p.muted), icon("tools", 12, p.muted), text(tool_label(&call.name)).size(11).color(p.muted)].spacing(5).align_y(Alignment::Center));
                        }
                        if !body.is_empty() && turn.status != Status::Running {
                            let mut actions=row![tooltip(button(icon("copy", 12, p.muted)).on_press(Message::Copy(body.clone())).padding(3).style(quiet_button), text(tr("Copy")).size(11), tooltip::Position::Bottom)].spacing(5);
                            if self.voice.speech_unavailable().is_none() {
                                let id=format!("{turn_index}:{entry_index}");
                                let speaking=self.voice.speaking.as_ref()==Some(&id);
                                actions=actions.push(icon_button(if speaking {"primitive-square"} else {"unmute"},if speaking {tr("Stop speaking")} else {tr("Read aloud")},Message::Voice(if speaking {voice::Action::StopSpeaking} else {voice::Action::Speak(id,body.clone())}),p));
                            }
                            assistant = assistant.push(actions);
                        }
                        let mut assistant_block = column![mouse_area(container(assistant).padding([0, 12]).width(Fill)).on_right_press(Message::MessageMenu(self.run_id, turn_index, entry_index))].spacing(4);
                        if self.message_menu == Some((self.run_id, turn_index, entry_index)) {
                            let mut menu = column![];
                            if !body.is_empty() { menu = menu.push(menu_action("copy", tr("Copy"), Message::Copy(body.clone()), p)); }
                            menu = menu.push(menu_action("arrow-up", tr("Resend prompt"), Message::Resend(self.run_id, turn_index), p));
                            assistant_block = assistant_block.push(container(menu).padding(5).width(Fill).style(move |_| panel(p.background, 5.0, Some(p.border))));
                        }
                        turn_block = turn_block.push(assistant_block);
                    }
                    Entry::Tool { id, name, approved, result, .. } => {
                        // The run's summary is computed once, at its first call; the rest follow its fold.
                        if super::tool_summary::starts_run(&turn.entries, entry_index) {
                            let run = super::tool_summary::Run::of(turn, entry_index);
                            // A failed run starts open unless the user chose otherwise.
                            run_open = self.tool_runs_open.get(&(self.run_id, turn_index, entry_index)).copied().unwrap_or_else(|| run.starts_open());
                            let toggle = Message::ToggleToolRun(self.run_id, turn_index, entry_index, !run_open);
                            turn_block = turn_block.push(container(super::tool_summary::pill(&run, run.label(tool_label), run_open, toggle, p)).padding([0, 12]));
                        }
                        if !run_open { continue; }
                        let failed = tool_failed(name, result);
                        let state = if failed && *approved { tr("Failed") } else if *approved { "" } else if imported { "Historical record" } else { "Denied / not run" };
                        let mut header = row![icon("chevron-right", 11, p.muted), icon(if *approved { "check" } else { "close" }, 11, p.muted),
                            text(tool_label(name)).size(11).color(p.muted), text(state).size(10).color(p.muted), Space::new().width(Fill),
                            button(icon("copy", 11, p.muted)).on_press(Message::Copy(super::tool_summary::readable(result))).padding(2).style(quiet_button)].spacing(5).align_y(Alignment::Center);
                        if *approved && !failed {
                            if let Some(session_id) = agent_pty_session_id(turn, id, name, result) {
                                header = header.push(button(text(tr("Open terminal")).size(10)).on_press(Message::OpenAgentTerminal(session_id)).padding([3, 7]).style(quiet_button));
                            }
                        }
                        turn_block = turn_block.push(container(column![header,
                            selection::plain(text(short(&super::tool_summary::readable(result), 1600)).size(11).font(Font::MONOSPACE).color(p.muted)).map(selection_message)].spacing(5)).padding([4, 12]));
                    }
                }
            }
            match &turn.status {
                Status::Interrupted if turn_index + 1 == self.history.turns.len() && self.chat.pause.active() => {
                    turn_block = turn_block.push(text(tr("Continuing…")).size(11).color(p.muted));
                }
                Status::Interrupted => turn_block = turn_block.push(text(tr("Stopped. Partial response saved.")).size(11).color(p.muted)),
                Status::Failed(reason) => turn_block = turn_block.push(container(column![
                    text(reason).size(12).color(p.notice_ink(true)),
                    text(tr("Send a follow-up to try again.")).size(11).color(p.notice_ink(false)),
                ].spacing(5)).padding([8, 12]).style(move |_| panel(p.background, 8.0, None))),
                _ => {},
            }
            messages = messages.push(container(turn_block).id(super::chat_scroll::turn_id(hud, turn_index)).width(Fill));
        }
        if visible_turns.end < self.history.turns.len() {
            messages = messages.push(row![
                self.history_button(Direction::Newer, tr("Show newer messages")),
                self.history_button(Direction::Latest, tr("Jump to latest")),
            ].spacing(8));
        }
        messages = self.append_routine_status(messages, p);
        for approval in &self.approvals { messages = messages.push(self.approval_view(approval)); }
        // The portal stage reads as one centred column (--portal conversation width), like the composer.
        let column: Element<'_, Message> = if self.artwork.is_some() && !hud { container(container(messages).max_width(portal_shell::CONVERSATION_WIDTH + 48.0)).center_x(Fill).into() } else { container(messages).width(Fill).into() };
        scrollable(column).id(super::chat_scroll::scroll_id(hud)).height(Fill)
            .on_scroll(move |viewport| Message::Scrolled(hud, viewport.absolute_offset_reversed().y < 48.0, viewport.absolute_offset())).into()
    }

    fn approval_view<'a>(&self, approval: &'a Approval) -> Element<'a, Message> {
        let p = palette(self.dark);
        let args = serde_json::from_str::<serde_json::Value>(&approval.call.arguments).ok().and_then(|v| serde_json::to_string_pretty(&v).ok()).unwrap_or_else(|| approval.call.arguments.clone());
        container(column![row![icon("shield", 15, p.accent), text(tr("Approval required")).size(13).font(medium())].spacing(8).align_y(Alignment::Center),
            text(tool_label(&approval.call.name)).size(12),
            scrollable(text(args).size(11).font(Font::MONOSPACE)).height(130),
            row![Space::new().width(Fill), button(text(tr("Deny")).size(12)).on_press(Message::Approve(approval.call.id.clone(), approval.generation, false)).padding([6, 12]).style(outline_button),
                button(text(tr("Allow once")).size(12)).on_press(Message::Approve(approval.call.id.clone(), approval.generation, true)).padding([6, 12]).style(primary_button)].spacing(8),
        ].spacing(10)).id(accessibility::APPROVAL).padding(14).width(Fill).style(move |_| panel(p.background, 8.0, Some(p.border))).into()
    }

    /// The dictation row: what the recorder is doing, how loud its input is and the words
    /// heard so far. The words are temporary until the recording's transcript arrives.
    fn dictation_status(&self, p: Palette) -> Element<'_, Message> {
        let heard: &str = if self.voice.transcript.is_empty() { &self.voice.preview } else { &self.voice.transcript };
        let label = if self.voice.authorizing {tr("Waiting for microphone and speech permission…")} else if self.voice.finishing {tr("Finishing dictation…")} else if heard.is_empty() {tr("Listening…")} else {heard};
        let mut status = row![icon("mic",12,p.accent)].spacing(6).align_y(Alignment::Center);
        if let Some(step) = self.voice.level.filter(|_| self.voice.recording) {
            status = status.push(container(iced::widget::progress_bar(0.0..=f32::from(voice::LEVEL_STEPS), f32::from(step)).girth(4)).width(36));
        }
        status.push(text(label).size(12).color(p.muted)).push(Space::new().width(Fill))
            .push(button(text(tr("Cancel")).size(11)).on_press(Message::Voice(voice::Action::CancelRecord)).padding([3,6]).style(quiet_button)).into()
    }
    /// The composer's model pill. A chat whose channel route overrides the profile names that
    /// route's provider, so the model shown came from somewhere other than this window's picker.
    fn model_pill<'a>(&'a self, label: &str, p: Palette) -> Element<'a, Message> {
        let pill = button(row![text(label.to_owned()).size(12).color(p.muted), icon("chevron-down", 11, p.muted)].spacing(4).align_y(Alignment::Center))
            .on_press(Message::Models(models::Action::Open)).padding([3, 7]).style(quiet_button);
        match self.channel_model() {
            Some(channel) => tooltip(pill, text(Self::channel_hint(channel)).size(11), tooltip::Position::Top).into(),
            None => pill.into(),
        }
    }

    /// The provider a channel route names on the composer's model pill.
    pub(super) fn channel_hint(channel: &chat_view::ChannelModel) -> String {
        crate::tr_format!("Channel route on {provider}", "渠道路由：{provider}", "通路路由：{provider}", provider = channel.provider)
    }

    fn connection_strip(&self, p: Palette) -> Option<Element<'_, Message>> {
        let notice = self.connection_notice()?;
        let mut strip = row![icon("warning", 12, p.muted), text(notice).size(11).color(p.muted)].spacing(6).align_y(Alignment::Center);
        if self.chat.is_remote() && self.chat.session_id().is_some() {
            strip = strip.push(button(text(crate::tr_format!("Retry", "重试", "重試")).size(11)).on_press(Message::RetryConnection).padding([3, 8]).style(quiet_button));
        }
        Some(strip.into())
    }

    /// A messaging chat keeps the name of a `/model` pick it can no longer run, so the composer
    /// says why that name is not the profile's model.
    fn channel_notice(&self, p: Palette) -> Option<Element<'_, Message>> {
        let channel = self.channel_model()?;
        if channel.available { return None; }
        let reason = channel.reason.clone().unwrap_or_else(|| crate::tr_format!("This chat's saved model endpoint is unavailable.", "此聊天保存的模型端点已不可用。", "此聊天儲存的模型端點已無法使用。").into());
        Some(row![icon("warning", 12, p.muted), text(reason).size(11).color(p.muted)].spacing(6).align_y(Alignment::Center).into())
    }

    pub(super) fn composer_view(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let bindings = self.shortcuts.bindings();
        let picking = self.picking_file();
        let slash_open = !slash::items(self).is_empty();
        let capturing_shortcut = self.shortcuts.is_capturing();
        let lines = self.composer.line_count().clamp(1, 7) as f32;
        let height = (lines * appearance::chat_size(18.0) + 8.0).clamp(26.0, appearance::chat_size(150.0));
        let editor = widget::text_editor(&self.composer).id(COMPOSER_ID).on_action(Message::Edit)
            .placeholder(composer_placeholder(self.current.as_ref().map(|c| c.id.as_str()), self.history.turns.is_empty())).font(appearance::font()).size(appearance::chat_size(13.0)).line_height(1.38).padding([4, 3]).height(height)
            .key_binding(move |press| composer_binding(press, slash_open, capturing_shortcut, picking, &bindings)).style(move |_, _| text_editor::Style { background: Background::Color(Color::TRANSPARENT), border: Border::default(), placeholder: p.muted, value: p.foreground, selection: p.secondary });
        let has_payload = self.composer_has_payload();
        let show_stop = shows_stop(self.running, self.chat.submitting, has_payload);
        let mut action = button(icon(if show_stop { "primitive-square" } else { "arrow-up" }, 14, p.background)).width(26).height(26).padding(6).style(send_button);
        if show_stop { action = action.on_press(Message::Stop); }
        else { action = action.on_press_maybe((has_payload && !self.connection_lost()).then_some(Message::Send)); }
        let shown = self.composer_config();
        let model = self.models.model_label(&shown);
        let pill = self.model_pill(&short(model, 24), p);
        let mut controls = row![pill].spacing(4).align_y(Alignment::Center);
        if reasoning::supports(self) {
            controls=controls.push(container(button(row![text(reasoning::label(self)).size(12).color(p.muted),icon("chevron-down",11,p.muted)].spacing(4)).on_press(Message::Reasoning(reasoning::Action::Open)).padding([3,7]).style(quiet_button)).id(reasoning::TRIGGER));
        }
        if self.offers_queue(has_payload) {
            controls = controls.push(icon_button(
                "layers",
                crate::tr_format!("Queue message · {}", "消息加入队列 · {}", "將訊息加入佇列 · {}", shortcuts::format_combo("mod+enter")),
                Message::Submit(chat_view::Delivery::Queue),
                p,
            ));
        }
        // Wake-word listening keeps the mic open but is not dictation.
        let dictation_busy=(self.voice.recording && !self.voice.wake_listening) || (self.voice.authorizing && !self.voice.wake_listening) || self.voice.finishing;
        let dictation_label=if self.voice.recording {tr("Finish dictation")} else if self.voice.authorizing || self.voice.finishing {tr("Cancel dictation")} else {self.voice.dictation_unavailable().unwrap_or(tr("Dictate"))};
        let dictation_action=if self.voice.recording && !self.voice.wake_listening {voice::Action::StopRecord} else if dictation_busy {voice::Action::CancelRecord} else {voice::Action::Record};
        let microphone=button(icon(if self.voice.recording {"primitive-square"} else {"mic"},13,if dictation_busy {p.accent} else {p.muted})).padding(5).style(quiet_button)
            .on_press_maybe((dictation_busy || self.voice.dictation_unavailable().is_none()).then_some(Message::Voice(dictation_action)));
        controls=controls.push(tooltip(microphone,text(dictation_label).size(11),tooltip::Position::Top));
        // Empty and idle, the action is the voice-conversation button (the round waveform).
        if !has_payload && !self.running && self.voice.dictation_unavailable().is_none() {
            let on = self.voice.conversation;
            let voice = button(icon("pulse", 14, if on { shell_art::accent().on() } else { p.background })).width(26).height(26).padding(6)
                .on_press(Message::Voice(voice::Action::Conversation(!on)))
                .style(move |theme, status| { let mut s = send_button(theme, status); if on { s.background = Some(shell_art::accent().fill().into()); } s });
            controls = controls.push(tooltip(voice, text(if on { tr("End voice conversation") } else { tr("Start voice conversation") }).size(11), tooltip::Position::Top));
        } else {
            controls = controls.push(tooltip(action, text(if show_stop { tr("Stop") } else if self.running { tr("Queue message") } else { tr("Send") }).size(11), tooltip::Position::Top));
        }
        let has_selection = self.composer.selection().is_some();
        let editor = mouse_area(crate::wayland::composer_input(editor)).on_right_press(Message::ComposerMenu);
        let surface: Element<'_, Message> = if self.artwork.is_some() {
            self.portal_composer(editor.into(), has_payload, show_stop)
        } else {
            container(row![
                icon_button("add", tr("Attach"), Message::ToggleAttach, p), editor, controls,
            ].spacing(4).align_y(Alignment::Center)).padding([8, 10]).width(Fill).style(move |_| panel(p.card, 4.0,
                Some(if has_payload || self.running { p.accent } else if self.dark { Color { a: 0.4, ..p.accent } } else { p.border }))).into()
        };
        let mut dock = column![].spacing(6);
        if self.voice.conversation {
            let state = if self.voice.speaking.is_some() { tr("Speaking…") } else if self.running { tr("Thinking…") } else if self.voice.recording { tr("Listening… pause to send") } else { tr("Voice conversation") };
            dock = dock.push(row![icon("pulse", 12, p.accent), text(state).size(12).color(p.muted), Space::new().width(Fill),
                button(text(tr("End")).size(11)).on_press(Message::Voice(voice::Action::Conversation(false))).padding([3, 8]).style(quiet_button)].spacing(6).align_y(Alignment::Center));
        }
        if dictation_busy { dock=dock.push(self.dictation_status(p)); }
        if let Some(error)=&self.voice.error {dock=dock.push(text(error).size(11).color(p.muted));}
        dock = dock.extend(self.channel_notice(p));
        dock = dock.extend(self.connection_strip(p));
        if let Some(current) = &self.current {
            for entry in &self.chat.pending_queue {
                let mut item = row![text(format!("{} · {}", entry.status, short(&entry.text, 100))).size(12).color(p.muted), Space::new().width(Fill)].spacing(6);
                if entry.status == "parked" {
                    item = item.push(button(text(tr("Resume")).size(11)).on_press(Message::GatewayQueue(current.id.clone(), entry.id.clone(), super::chat_view::QueueAction::Resume)).style(quiet_button));
                }
                if matches!(entry.status.as_str(), "queued" | "parked") {
                    item = item.push(icon_button("close", tr("Cancel queued message"), Message::GatewayQueue(current.id.clone(), entry.id.clone(), super::chat_view::QueueAction::Cancel), p));
                }
                if entry.status == "unknown" {
                    item = item.push(button(text(tr("Mark interrupted and resume queue")).size(11)).on_press(Message::GatewayQueue(current.id.clone(), entry.id.clone(), super::chat_view::QueueAction::MarkInterrupted(entry.generation))).style(quiet_button));
                }
                dock = dock.push(item);
            }
        }
        if self.chat_project().is_some() {
            let branch = self.git.branch_label().unwrap_or(self.chat_project().map(|p| p.name.as_str()).unwrap_or(tr("No workspace")));
            dock = dock.push(button(row![icon("git-branch", 12, hex(0x1f8a65)), text(branch).size(11).color(p.muted)].spacing(5).align_y(Alignment::Center))
                .on_press(Message::Navigate(Screen::Git)).padding([2, 6]).style(quiet_button));
        }
        dock = dock.extend(self.goal_row());
        #[cfg(feature = "prompt-history")]
        {
            dock = dock.extend(crate::profile_settings::recall_hint(self));
        }
        if let Some(popup) = slash::popup(self) { dock = dock.push(popup); }
        if self.composer_menu {
            let has_text = !self.composer.is_empty();
            let mut menu = column![];
            if has_selection { menu = menu.push(menu_action("content-cut", tr("Cut"), Message::ComposerCut, p)); }
            if has_selection { menu = menu.push(menu_action("copy", tr("Copy"), Message::ComposerCopy, p)); }
            menu = menu.push(menu_action("clipboard", tr("Paste"), Message::ComposerPaste, p));
            if has_text { menu = menu.push(menu_action("select-all", tr("Select all"), Message::ComposerSelectAll, p)); }
            dock = dock.push(container(menu).padding(5).width(Fill).style(move |_| panel(p.background, 5.0, Some(p.border))));
        }
        // Keep the editor at a stable tree position as menus, suggestions and queued turns change.
        let dock = column![dock, surface].spacing(6);
        container(dock).padding(Padding { top: 8.0, right: 16.0, bottom: 10.0, left: 16.0 }).width(Fill).into()
    }

    /// The selected chat's standing goal: its state and progress, and a dismiss affordance only
    /// while a fresh snapshot says it is idle. The decision is `chat_view::goal`'s; this draws it.
    fn goal_row(&self) -> Option<Element<'_, Message>> {
        use crate::chat_view::approval_mode::goal::{self, Status};
        let now = goal::now_ms();
        let snapshot = self.chat.goal.current(self.chat.session_id(), self.run_id)?;
        let goal = snapshot.goal.as_ref()?;
        let p = palette(self.dark);
        let color = match goal.status {
            Status::Active => p.accent,
            Status::Paused => p.muted,
            Status::Done => p.muted,
        };
        let mut line = row![
            icon("zap", 12, color),
            text(short(&goal.title, 60)).size(12).color(p.foreground),
            text(goal::summary(snapshot, self.running, now).unwrap_or_default()).size(11).color(p.muted),
            Space::new().width(Fill),
        ].spacing(6).align_y(Alignment::Center);
        if self.chat.goal.can_dismiss(self.chat.session_id(), self.run_id, now, self.running) {
            line = line.push(icon_button("close", crate::tr_format!("Dismiss goal", "关闭目标", "關閉目標"), Message::Goal(goal::Action::Dismiss), p));
        }
        Some(line.into())
    }

    fn capabilities(&self) -> Element<'_, Message> {
        capabilities::view(self)
    }

    fn artifacts(&self) -> Element<'_, Message> {
        // The portal shell shows the redesign's Library page instead (artifacts/portal.rs).
        let library = self.artifacts.view(self.dark, false, self.running, self.webview.offered_link()).map(Message::Artifacts);
        column![page_title(tr("Library")), library].height(Fill).into()
    }


    fn workspaces(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        if self.connections.config.mode != super::connections::Mode::Local {
            let mut scopes = column![text(tr("Gateway scopes")).size(18).font(medium())].spacing(8);
            if self.chat.scopes_available {
                scopes = scopes.push(button(text(if self.chat.scope.is_none() { tr("General · selected") } else { tr("General") }).size(13)).padding(10).width(Fill).style(quiet_button).on_press_maybe((!self.running).then_some(Message::GatewayScope(None))));
                for (id, name) in &self.chat.remote_projects {
                    let label = if self.chat.scope.as_ref() == Some(id) { crate::tr_format!("{name} · selected", "{name} · 已选中", "{name} · 已選取") } else { name.clone() };
                    scopes = scopes.push(button(text(label).size(13)).padding(10).width(Fill).style(quiet_button).on_press_maybe((!self.running).then(|| Message::GatewayScope(Some(id.clone())))));
                }
            } else {
                scopes = scopes.push(text(tr("This gateway does not advertise project-scoped chat lists.")).size(13).color(p.muted));
            }
            scopes = scopes.push(button(text(tr("Close")).size(12)).style(quiet_button).on_press(Message::Navigate(Screen::Chat)));
            return container(container(scopes).padding(24).width(560).style(move |_| panel(p.background, 9.0, Some(p.border)))).center_x(Fill).center_y(Fill).height(Fill).into();
        }
        let mut list = column![].spacing(6);
        let last = self.projects.len().saturating_sub(1);
        for (index, project) in self.projects.iter().enumerate() {
            if let Some((id, name)) = &self.workspace_rename && id == &project.id {
                list = list.push(row![
                    crate::wayland::ime_input(text_input(tr("Project name"), name).size(13).padding(9).style(field_input)
                        .on_input(Message::WorkspaceName).on_submit(Message::SaveWorkspaceName)),
                    button(text(tr("Save")).size(12)).style(primary_button).on_press(Message::SaveWorkspaceName),
                    button(text(tr("Cancel")).size(12)).style(quiet_button).on_press(Message::CancelWorkspaceRename),
                ].spacing(8).align_y(Alignment::Center));
                continue;
            }
            let mut item = button(row![icon("folder", 15, p.muted), column![text(&project.name).size(13), text(project.path.to_string_lossy().into_owned()).size(11).color(p.muted)].spacing(3)].spacing(10).align_y(Alignment::Center))
                .padding(10).width(Fill).style(quiet_button);
            if !self.running { item = item.on_press(Message::SelectWorkspace(Some(project.id.clone()))); }
            let mut actions = row![item].align_y(Alignment::Center);
            if index > 0 { actions = actions.push(icon_button("arrow-up", tr("Move up"), Message::MoveWorkspace(project.id.clone(), true), p)); }
            if index < last { actions = actions.push(icon_button("arrow-down", tr("Move down"), Message::MoveWorkspace(project.id.clone(), false), p)); }
            list = list.push(actions.push(icon_button("edit", tr("Rename project"), Message::RenameWorkspace(project.id.clone()), p)));
        }
        let mut path = text_input(tr("Project folder"), &self.workspace_path).padding(9).size(13).style(field_input);
        let mut browse = button(text(tr("Browse…")).size(12)).padding([8, 12]).style(outline_button);
        let mut add = button(text(tr("Add project")).size(12)).padding([8, 12]).style(primary_button);
        if !self.running { path = path.on_input(Message::WorkspacePath).on_submit(Message::AddWorkspace); browse = browse.on_press(Message::BrowseWorkspace); if !self.workspace_path.trim().is_empty() { add = add.on_press(Message::AddWorkspace); } }
        let path = crate::wayland::ime_input(path);
        let content = container(scrollable(column![row![text(tr("Projects")).size(18).font(medium()), Space::new().width(Fill), icon_button("close", tr("Close"), Message::Navigate(Screen::Chat), p)].align_y(Alignment::Center),
            list, text(tr("Project folder")).size(12), path, row![browse, Space::new().width(Fill), add].spacing(8),
            super::project_discovery::suggestions(self),
        ].spacing(16))).padding(24).width(560).max_height(640).style(move |_| panel(p.background, 9.0, Some(p.border)));
        container(content).center_x(Fill).center_y(Fill).height(Fill).into()
    }

    fn about(&self) -> Element<'_, Message> {
        let p = palette(self.dark);
        let data = Session::default_dir().map(|p| p.display().to_string()).unwrap_or_default();
        container(container(column![row![text(tr("About Mercury")).size(20).font(medium()), Space::new().width(Fill), icon_button("close", tr("Close"), Message::Navigate(Screen::Chat), p)].align_y(Alignment::Center),
            text(format!("Mercury {}", crate::updates::current())).size(13), text(crate::tr_format!("Local profile: {}", "本地配置文件：{}", "本機設定檔：{}", super::profiles::current_name())).size(13),
            text(data).size(11).font(Font::MONOSPACE).color(p.muted),
            button(text(tr("Import sessions")).size(12)).on_press(Message::Navigate(Screen::Import)).padding([7, 10]).style(outline_button),
        ].spacing(18)).padding(26).width(600).style(move |_| panel(p.background, 9.0, Some(p.border)))).center_x(Fill).center_y(Fill).height(Fill).into()
    }
}

pub(super) fn medium() -> Font { Font { weight: iced::font::Weight::Medium, ..appearance::font() } }
/// Fit a label to display columns without splitting a grapheme or its variation selector.
pub(super) fn short(value: &str, limit: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    if limit == 0 { return String::new(); }
    let mut columns = 0;
    let mut cut = 0;
    for (offset, cluster) in value.grapheme_indices(true) {
        columns += cluster.width();
        if columns > limit { return format!("{}…", &value[..cut]); }
        if columns < limit { cut = offset + cluster.len(); }
    }
    value.into()
}
pub(super) fn tool_label(name: &str) -> &str { match name { "get_current_time" => tr("Read system clock"), "read_file" => tr("Read file"), "list_directory" => tr("List directory"), "search_files" => tr("Search files"), "write_file" => tr("Write file"), "skills_list" => tr("Skills"), "skill_view" => tr("Read skill"), _ => name } }
fn section_label(label: &str, count: Option<String>, p: Palette) -> Element<'_, Message> {
    // sidebar-label.tsx: an 8px dithered square in the theme primary, not a glyph.
    let dot = container(Space::new().width(8).height(8)).style(move |_| container::Style {
        background: Some(Color { a: 0.55, ..p.accent }.into()), border: Border { radius: 1.0.into(), width: 1.0, color: p.accent }, ..Default::default() });
    row![dot, text(label).size(10).font(medium()).color(p.accent), text(count.unwrap_or_default()).size(11).color(p.muted)].spacing(7).align_y(Alignment::Center).padding([7, 8]).into()
}
pub(super) fn icon<'a>(name: &str, size: u16, color: Color) -> widget::Text<'a> {
    let glyph = match name { "robot" => '\u{ec20}', "symbol-misc" => '\u{eb63}', "comment" => '\u{ea6b}', "files" => '\u{eaf0}', "watch" => '\u{eb7c}',
        "search" => '\u{ea6d}', "pinned" => '\u{eba0}', "list-filter" => '\u{eb83}', "settings-gear" => '\u{eb51}',
        "layout-sidebar-left" => '\u{ebf3}', "layout-sidebar-right" => '\u{ebf4}', "arrow-swap" => '\u{ebcb}', "layout" => '\u{ebeb}',
        "multiple-windows" => '\u{eb78}', "comment-discussion" => '\u{eac7}', "screen-full" => '\u{eb4c}', "screen-normal" => '\u{eb4d}', "close" => '\u{ea76}', "add" => '\u{ea60}', "mic" => '\u{ec12}', "unmute" => '\u{eb75}', "arrow-up" => '\u{eaa1}',
        "arrow-down" => '\u{ea9a}', "git-branch" => '\u{ec6f}', "folder" => '\u{ea83}', "chevron-up" => '\u{eab7}', "chevron-down" => '\u{eab4}', "chevron-right" => '\u{eab6}', "chevron-left" => '\u{eab5}', "cloud" => '\u{ebaa}', "bell-slash" => '\u{ec08}', "arrow-left" => '\u{ea9b}',  "arrow-right" => '\u{ea9c}', "hubot" => '\u{eb08}', "organization" => '\u{ea7e}', "new-folder" => '\u{ea80}', "link-external" => '\u{eb14}',
        "home" => '\u{eb06}', "account" => '\u{eb99}', "circle-filled" => '\u{ea71}', "bell" => '\u{eaa2}', "terminal" => '\u{ea85}', "refresh" => '\u{eb37}',
        "folder-opened" => '\u{eaf7}', "file" => '\u{ea7b}', "eye" => '\u{ea70}', "eye-closed" => '\u{eae7}', "three-bars" => '\u{eb6a}', "warning" => '\u{ea6c}', "loading" => '\u{eb19}',
        "layers" => '\u{ebd2}', "archive" => '\u{ea98}', "edit" => '\u{ea73}', "list-unordered" => '\u{eb17}', "debug-pause" => '\u{ead1}', "play" => '\u{eb2c}', "save" => '\u{eb4b}',
        "zap" => '\u{ea86}', "pulse" => '\u{eb31}', "error" => '\u{ea87}', "smiley" => '\u{eb54}', "trash" => '\u{ea81}', "sparkle" => '\u{ec10}', "plug" => '\u{eb2d}', "dash" => '\u{eacc}', "hash" => '\u{ea90}',
        "copy" => '\u{ebcc}', "dashboard" => '\u{eacd}', "file-media" => '\u{eaea}', "link" => '\u{eb15}', "zoom-in" => '\u{eb81}', "zoom-out" => '\u{eb82}', "desktop-download" => '\u{ea78}', "ellipsis" => '\u{ea7c}', "check" => '\u{eab2}', "tools" => '\u{eb6d}', "shield" => '\u{eb53}', "remote" => '\u{eb3a}', "root-folder" => '\u{eb46}', "primitive-square" => '\u{ea72}', "clock" => '\u{ea82}', "check-all" => '\u{ebb1}', "globe" => '\u{eb01}', "library" => '\u{eb9c}', "graph-line" => '\u{ebe2}', "ruby" => '\u{eb48}', "arrow-both" => '\u{ea99}', "window" => '\u{eb7f}', "settings" => '\u{eb52}', "extensions" => '\u{eae6}', "newline" => '\u{ebea}', _ => '\u{ea71}' };
    text(glyph.to_string()).font(Font::with_name("codicon")).size(u32::from(size)).color(color)
}
fn shortcut_tooltip(label: &str, shortcut: Option<String>) -> String {
    match shortcut {
        Some(shortcut) => format!("{label} · {shortcut}"),
        None => label.to_owned(),
    }
}
impl Mercury {
    /// A draft can be queued behind a running reply or one that is continuing after a pause.
    pub(super) fn offers_queue(&self, has_payload: bool) -> bool {
        (self.running || self.chat.pause.active()) && has_payload && !self.chat.held.blocks_queue() && !self.connection_lost()
    }
}

fn icon_button<'a>(
    name: &str,
    label: impl iced::widget::text::IntoFragment<'a>,
    message: Message,
    p: Palette,
) -> Element<'a, Message> {
    tooltip(button(icon(name, 14, p.muted)).on_press(message).width(24).height(24).padding(5).style(quiet_button), text(label).size(11), tooltip::Position::Bottom).into()
}
pub(super) fn session_tab_menu<'a>(
    state: &tabs::State, id: String, index: usize, offset: f32, portal: bool, p: Palette,
) -> Element<'a, Message> {
    let has_others = state.entries.len() > 1;
    let has_right = index + 1 < state.entries.len();
    let (scroll, inset) = if portal {
        (state.portal_scroll_x, tabs::PORTAL_HEADER_PADDING_X)
    } else {
        (state.scroll_x, tabs::HEADER_PADDING_X)
    };
    responsive(move |size| {
        let (left, width) = tabs::menu_layout(offset, scroll, size.width, inset);
        let mut menu = column![menu_action("close", tr("Close"), Message::Tab(tabs::Action::Close(id.clone())), p)].spacing(1);
        if has_others {
            menu = menu.push(menu_action("close", tr("Close others"), Message::Tab(tabs::Action::CloseOthers(id.clone())), p));
        }
        if has_right {
            menu = menu.push(menu_action("chevron-right", tr("Close to the right"), Message::Tab(tabs::Action::CloseToRight(id.clone())), p));
        }
        menu = menu.push(menu_action("close", tr("Close all"), Message::Tab(tabs::Action::CloseAll), p))
            .push(menu_action("close", tr("Dismiss"), Message::Tab(tabs::Action::Dismiss), p));
        let card = container(menu).width(width).padding(4).style(move |_| panel(p.background, 5.0, Some(p.border)));
        container(card).padding(Padding { top: 2.0, right: inset, bottom: 4.0, left }).width(Fill).into()
    }).height(Length::Shrink).into()
}

pub(super) fn menu_action<'a>(name: &str, label: &'a str, message: Message, p: Palette) -> Element<'a, Message> {
    button(row![icon(name, 14, p.muted), text(label).size(12)].spacing(8).align_y(Alignment::Center)).on_press(message).padding([7, 8]).width(Fill).style(quiet_button).into()
}
pub(super) fn panel(background: Color, radius: f32, border: Option<Color>) -> container::Style {
    container::Style { background: Some(background.into()), border: Border { color: border.unwrap_or(Color::TRANSPARENT), width: if border.is_some() { 1.0 } else { 0.0 }, radius: radius.into() }, ..Default::default() }
}
/// STATUSBAR_ACTION_CLASS: full-height, 11px, tertiary text, hover tint; `active` is the bg-accent/55 state.
fn bar_button(theme: &Theme, status: button::Status, active: bool) -> button::Style {
    let p = theme.palette();
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style { background: (active || hover).then_some(Color { a: if active { 0.10 } else { 0.06 }, ..p.text }.into()),
        text_color: p.text, border: Border::default(), ..Default::default() }
}
fn bar_item<'a>(glyph: &str, label: String, title: &str, message: Message, active: bool, p: Palette) -> Element<'a, Message> {
    let tint = if active { p.foreground } else { p.muted };
    let mut content = row![icon(glyph, 12, tint)].spacing(4).height(20).align_y(Alignment::Center);
    if !label.is_empty() { content = content.push(text(label).size(11).color(tint)); }
    tooltip(button(content).on_press(message).height(20).padding([0, 6]).style(move |t, s| bar_button(t, s, active)),
        text(title.to_owned()).size(11), tooltip::Position::Top).into()
}
/// use-composer-placeholder.ts: a starter (new chat) or continuation (existing
/// chat), picked once per conversation and stable while it stays open.
fn composer_placeholder(conversation: Option<&str>, fresh: bool) -> &'static str {
    const STARTERS: [&str; 7] = ["What are we building?", "Give Mercury a task", "What's on your mind?", "Describe what you need", "What should we tackle?", "Ask anything", "Start with a goal"];
    const FOLLOW_UPS: [&str; 7] = ["Send a follow-up", "Add more context", "Refine the request", "What's next?", "Keep it going", "Push it further", "Adjust or continue"];
    let list = if fresh { &STARTERS } else { &FOLLOW_UPS };
    let seed = conversation.unwrap_or_default().bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    tr(list[seed as usize % list.len()])
}
/// PageHeader H1: the display face at 40px on the page's 60px top.
/// A portal page's stage: its column centred at the page width, the page's own top inset.
fn page_stage(content: Element<'_, Message>) -> Element<'_, Message> {
    container(container(content).max_width(super::portal_shell::PAGE_COLUMN).height(Fill))
        .center_x(Fill).height(Fill).padding(Padding { top: 18.0, right: 40.0, bottom: 24.0, left: 40.0 }).into()
}

fn page_title<'a>(title: &'a str) -> Element<'a, Message> {
    container(text(title).size(40).font(appearance::DISPLAY_FONT).line_height(1.1)).padding(Padding { top: 60.0, right: 40.0, bottom: 12.0, left: 40.0 }).into()
}
/// The session status dot before a tab label: a hollow ring while idle.
fn tab_dot<'a>(active: bool, p: Palette) -> Element<'a, Message> {
    container(Space::new().width(6).height(6)).style(move |_| container::Style {
        border: Border { color: if active { p.foreground } else { p.muted }, width: 1.0, radius: 3.0.into() }, ..Default::default() }).into()
}
/// Left sidebar width of the original layout (260 logical px).
const SIDEBAR_WIDTH: f32 = 260.0;
/// Uppercase tab labels. Iced has no letter-spacing, and the UI font lacks
/// hair spaces, so labels are drawn as-is.
fn spaced(label: &str) -> String { label.to_owned() }
fn keycap<'a>(label: String, p: Palette) -> Element<'a, Message> {
    container(text(label).size(10).color(p.ink(0.8)))
        .padding([0, 5])
        .center_y(18)
        .style(move |_| panel(Color { a: 0.5, ..p.secondary }, 4.0, Some(p.border))).into()
}
/// Pane divider: a single hairline in the border ink (flat, not boxed).
fn hairline<'a>(p: Palette) -> rule::Rule<'a, Theme> {
    rule::vertical(1).style(move |theme| rule::Style { color: p.border, ..rule::default(theme) })
}
pub(super) fn quiet_button(theme: &Theme, status: button::Status) -> button::Style {
    let p = theme.palette(); button::Style { background: (status == button::Status::Hovered).then_some(appearance::srgb_mix(p.background, p.text, 0.06).into()), text_color: p.text,
        border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }
}
fn nav_button(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let p = theme.palette(); button::Style { background: (selected || status == button::Status::Hovered).then_some(appearance::srgb_mix(p.background, p.text, if selected { 0.08 } else { 0.04 }).into()),
        text_color: p.text, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }
}
fn primary_button(theme: &Theme, status: button::Status) -> button::Style {
    button::Style { background: Some(Color { a: if status == button::Status::Disabled { 0.4 } else { 1.0 }, ..theme.palette().primary }.into()), text_color: Color::WHITE,
        border: Border { radius: 4.0.into(), ..Default::default() }, ..Default::default() }
}
fn send_button(theme: &Theme, status: button::Status) -> button::Style {
    button::Style { background: Some(Color { a: if status == button::Status::Disabled { 0.3 } else { 1.0 }, ..theme.palette().text }.into()), text_color: theme.palette().background,
        border: Border { radius: 99.0.into(), ..Default::default() }, ..Default::default() }
}
fn outline_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = quiet_button(theme, status); style.border.width = 1.0; style.border.color = Color { a: 0.18, ..theme.palette().text }; style
}
fn field_input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status); style.background = theme.palette().background.into(); style.border.radius = 4.0.into(); style
}
fn search_input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = field_input(theme, status); style.background = Color::TRANSPARENT.into(); style.border = Border::default(); style
}

/// Image and SVG handles built once per source. A handle created inside `view` gets a fresh id on
/// every redraw, so iced would decode and upload the same picture again each frame.
pub(super) fn static_image(bytes: &'static [u8]) -> iced::widget::image::Handle {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, iced::widget::image::Handle>>> = std::sync::LazyLock::new(Default::default);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entry(bytes.as_ptr() as usize).or_insert_with(|| iced::widget::image::Handle::from_bytes(bytes)).clone()
}
pub(super) fn cached_svg(source: String) -> iced::widget::svg::Handle {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, iced::widget::svg::Handle>>> = std::sync::LazyLock::new(Default::default);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = cache.get(&source) { return handle.clone() }
    let handle = iced::widget::svg::Handle::from_memory(source.clone().into_bytes());
    cache.insert(source, handle.clone());
    handle
}

#[cfg(test)]
#[path = "composer_focus_tests.rs"]
mod composer_focus_tests;

/// A user prompt: a full-width card in the classic shell; in portal, a right-aligned bubble
/// that hugs its text up to most of the column, like the redesign's message-user.
fn user_bubble<'a>(content: Element<'a, Message>, portal: bool, p: Palette) -> Element<'a, Message> {
    if !portal {
        return container(content).padding([9, 12]).width(Fill)
            .style(move |_| panel(p.card, 4.0, Some(Color { a: 0.5, ..p.border }))).into();
    }
    let bubble = container(content).padding([10, 14]).max_width(CONVERSATION_BUBBLE)
        .style(move |_| panel(p.ink(0.07), 12.0, None));
    container(bubble).width(Fill).align_x(iced::alignment::Horizontal::Right).into()
}

const CONVERSATION_BUBBLE: f32 = 560.0;

fn rendered_text(text: &markdown::Text, settings: markdown::Settings) -> String {
    text.spans(settings.style).iter().map(|span| span.text.as_ref()).collect()
}

/// Replies in the bundled faces. iced draws **strong** at `Weight::Bold`, which Mona Sans does not
/// ship (Regular, Medium, SemiBold), and cosmic-text's fallback then takes another family's bold:
/// a monospace face mid-sentence. Strong spans take SemiBold, the heaviest face Mercury bundles.
impl<'a> markdown::Viewer<'a, Message> for Reply {
    fn on_link_click(url: markdown::Uri) -> Message { Message::Link(url) }

    fn paragraph(&self, settings: markdown::Settings, text: &markdown::Text) -> Element<'a, Message> {
        let spans: Vec<_> = text.spans(settings.style).iter().cloned().map(|mut span| {
            if let Some(font) = span.font.as_mut() && font.weight == iced::font::Weight::Bold { font.weight = iced::font::Weight::Semibold; }
            span
        }).collect();
        let content = selection::rich(spans.into(), settings.text_size, None).map(selection_message);
        self.caption(content, None, || rendered_text(text, settings))
    }

    fn heading(&self, settings: markdown::Settings, level: &'a markdown::HeadingLevel, text: &'a markdown::Text, index: usize) -> Element<'a, Message> {
        let heading = selection::heading(settings, level, text, index).map(selection_message);
        self.caption(heading, Some(accessibility::HEADING), || rendered_text(text, settings))
    }

    fn code_block(&self, settings: markdown::Settings, _: Option<&'a str>, _: &'a str, lines: &'a [markdown::Text]) -> Element<'a, Message> {
        let block = selection::code(settings, lines).map(selection_message);
        self.caption(block, None, || lines.iter().map(|line| rendered_text(line, settings)).collect::<Vec<_>>().join("\n"))
    }

    fn image(&self, settings: markdown::Settings, _: &'a markdown::Uri, _: &'a str, alt: &markdown::Text) -> Element<'a, Message> {
        let image = container(widget::rich_text(alt.spans(settings.style)).on_link_click(Message::Link))
            .padding(settings.spacing.0).class(<Theme as markdown::Catalog>::code_block());
        self.caption(image.into(), Some(accessibility::IMAGE), || rendered_text(alt, settings))
    }
}

#[cfg(test)]
#[path = "tool_summary_view_tests.rs"]
mod tool_summary_view_tests;

/// The composer editor's key decision: the slash popup and the host's own shortcuts answer first,
/// then Enter sends, queues, resumes or replaces, Insert pastes or copies, and every other key is
/// the editor's own. The widget calls this for each press, so it is also what the tests drive.
fn composer_binding(
    press: text_editor::KeyPress,
    slash_open: bool,
    capturing_shortcut: bool,
    picking: bool,
    bindings: &shortcuts::Bindings,
) -> Option<text_editor::Binding<Message>> {
    use keyboard::key::Named;
    if picking || !matches!(press.status, text_editor::Status::Focused { .. }) { return None; }
    // While the slash popup is open it owns the arrows, Tab, Enter and Escape.
    if slash_open && !press.modifiers.command() && !press.modifiers.shift() {
        match press.key {
            keyboard::Key::Named(Named::ArrowUp) => return Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Up))),
            keyboard::Key::Named(Named::ArrowDown) => return Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Down))),
            keyboard::Key::Named(Named::Tab | Named::Enter) => return Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Accept))),
            keyboard::Key::Named(Named::Escape) => return Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Dismiss))),
            _ => {}
        }
    }
    // A key the host owns — pressed while a shortcut is being captured, or carrying a binding —
    // never reaches the composer's own Enter, Insert or native decision.
    if capturing_shortcut || bindings.action_for_key(&press.key, press.physical_key, press.modifiers, true).is_some() { None }
    else if let Some(message) = composer_enter(&press.key, press.modifiers) { Some(text_editor::Binding::Custom(message)) }
    else if matches!(press.status, text_editor::Status::Focused { .. }) && press.key == keyboard::Key::Named(Named::Insert) && press.modifiers == keyboard::Modifiers::SHIFT { Some(text_editor::Binding::Paste) }
    else if matches!(press.status, text_editor::Status::Focused { .. }) && press.key == keyboard::Key::Named(Named::Insert) && press.modifiers == keyboard::Modifiers::CTRL { Some(text_editor::Binding::Copy) }
    else { text_editor::Binding::from_key_press(press) }
}

/// What Enter does in the composer: Alt+Enter replaces the running reply with the draft,
/// Command/Ctrl+Enter queues (Shift resumes the queue), and plain Enter sends. Shift on its
/// own stays a newline for the editor, and every other key keeps its own binding.
fn composer_enter(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Message> {
    if !matches!(key, keyboard::Key::Named(keyboard::key::Named::Enter)) {
        return None;
    }
    if modifiers.alt() {
        Some(Message::Submit(chat_view::Delivery::Interrupt))
    } else if modifiers.command() && modifiers.shift() {
        Some(Message::QueueResume)
    } else if modifiers.command() {
        Some(Message::Submit(chat_view::Delivery::Queue))
    } else if modifiers.shift() {
        None
    } else {
        Some(Message::Send)
    }
}

/// One composer key press, focused, as the widget would report it.
#[cfg(test)]
fn composer_press(key: keyboard::Key, code: keyboard::key::Code, modifiers: keyboard::Modifiers) -> text_editor::KeyPress {
    text_editor::KeyPress {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Code(code),
        modifiers,
        text: None,
        status: text_editor::Status::Focused { is_hovered: false },
    }
}

#[cfg(test)]
#[test]
fn a_captured_or_bound_key_never_reaches_the_composer() {
    use keyboard::{Modifiers, key::Named};
    let bindings = shortcuts::Bindings::default();
    let enter = || composer_press(keyboard::Key::Named(Named::Enter), keyboard::key::Code::Enter, Modifiers::empty());
    let debug = |press: text_editor::KeyPress| format!("{:?}", composer_binding(press, false, false, false, &bindings));

    // Capturing a shortcut owns every key, including the one the composer would send with.
    assert_eq!(format!("{:?}", composer_binding(enter(), false, true, false, &bindings)), "None",
        "a shortcut being captured swallows Enter");
    // A key that already has a binding is the host's, so it never types into the composer.
    let bound = composer_press(keyboard::Key::Character("k".into()), keyboard::key::Code::KeyK, Modifiers::COMMAND);
    assert!(bindings.action_for_key(&bound.key, bound.physical_key, bound.modifiers, true).is_some(),
        "test premise: mod+K is bound, and allowed inside the composer");
    assert_eq!(format!("{:?}", composer_binding(bound, false, false, false, &bindings)), "None", "a bound shortcut is the host's");
    // A file picker owns the keys while it is open.
    assert_eq!(format!("{:?}", composer_binding(enter(), false, false, true, &bindings)), "None",
        "a file picker swallows Enter");
    // Control: with neither capture nor a binding, Enter is the composer's to send.
    assert_eq!(debug(enter()), "Some(Custom(Send))");
    // The slash popup still owns Enter while it is open.
    assert_eq!(format!("{:?}", composer_binding(enter(), true, false, false, &bindings)), "Some(Custom(Slash))");
}

#[cfg(test)]
#[test]
fn the_slash_popup_owns_its_keys_and_insert_pastes_or_copies() {
    use keyboard::{Key, Modifiers, key::{Code, Named}};
    let bindings = shortcuts::Bindings::default();
    let named = |key: Named, code: Code, modifiers: Modifiers| composer_press(Key::Named(key), code, modifiers);

    // The open popup owns the arrows, Tab and Escape.
    assert!(matches!(composer_binding(named(Named::ArrowUp, Code::ArrowUp, Modifiers::empty()), true, false, false, &bindings),
        Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Up)))));
    assert!(matches!(composer_binding(named(Named::ArrowDown, Code::ArrowDown, Modifiers::empty()), true, false, false, &bindings),
        Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Down)))));
    assert!(matches!(composer_binding(named(Named::Tab, Code::Tab, Modifiers::empty()), true, false, false, &bindings),
        Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Accept)))));
    assert!(matches!(composer_binding(named(Named::Escape, Code::Escape, Modifiers::empty()), true, false, false, &bindings),
        Some(text_editor::Binding::Custom(Message::Slash(slash::Action::Dismiss)))));
    // A Command chord is not the popup's: Enter still queues.
    assert_eq!(format!("{:?}", composer_binding(named(Named::Enter, Code::Enter, Modifiers::COMMAND), true, false, false, &bindings)),
        "Some(Custom(Submit(Queue)))");

    // Shift+Enter is the editor's own newline, never a paste: only Insert pastes or copies.
    assert!(matches!(composer_binding(named(Named::Enter, Code::Enter, Modifiers::SHIFT), false, false, false, &bindings),
        Some(text_editor::Binding::Enter)));
    assert!(matches!(composer_binding(named(Named::Insert, Code::Insert, Modifiers::SHIFT), false, false, false, &bindings),
        Some(text_editor::Binding::Paste)));
    assert!(matches!(composer_binding(named(Named::Insert, Code::Insert, Modifiers::CTRL), false, false, false, &bindings),
        Some(text_editor::Binding::Copy)));
    assert!(composer_binding(named(Named::Insert, Code::Insert, Modifiers::empty()), false, false, false, &bindings).is_none(),
        "a plain Insert is neither a paste nor a copy");

    // Command with an ordinary key stays the editor's own Select All, never a copy. `COMMAND` is
    // Command on macOS and Ctrl elsewhere; the pinned iced_widget 0.14.2 reads a literal Ctrl+A as
    // Home on macOS, so the chord has to be spelled the way the editor spells it.
    assert!(matches!(composer_binding(composer_press(Key::Character("a".into()), Code::KeyA, Modifiers::COMMAND), false, false, false, &bindings),
        Some(text_editor::Binding::SelectAll)));
}

/// A send awaiting acknowledgement can be cancelled, and a running reply with an empty
/// composer can be stopped; a running reply with a draft offers Queue or Send now instead.
pub(super) fn shows_stop(running: bool, submitting: bool, has_payload: bool) -> bool {
    (submitting && !running) || (running && !has_payload)
}

#[cfg(test)]
#[test]
fn the_composers_enter_bindings_stay_apart() {
    use keyboard::{Key, Modifiers, key::Named};
    let enter = Key::Named(Named::Enter);
    let debug = |key: &Key, modifiers: Modifiers| format!("{:?}", composer_enter(key, modifiers));
    assert_eq!(debug(&enter, Modifiers::ALT), "Some(Submit(Interrupt))", "alt+enter replaces the reply");
    // `COMMAND` is Command on macOS and Ctrl on Windows and Linux, which is what the handler reads.
    assert_eq!(debug(&enter, Modifiers::COMMAND), "Some(Submit(Queue))");
    assert_eq!(debug(&enter, Modifiers::COMMAND | Modifiers::SHIFT), "Some(QueueResume)");
    assert_eq!(debug(&enter, Modifiers::SHIFT), "None", "shift+enter is a newline");
    assert_eq!(debug(&enter, Modifiers::empty()), "Some(Send)");
    assert_eq!(debug(&Key::Character("a".into()), Modifiers::ALT), "None", "other keys keep their binding");
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod transcript_tests;
