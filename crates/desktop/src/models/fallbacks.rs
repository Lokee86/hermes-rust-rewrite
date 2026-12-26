use crate::i18n::tr;
use super::{Action as ModelAction, Mercury, Message};
use crate::appearance::text;
use crate::focus_order::editable;
use mercury_engine::{ProviderKind, cliproxyapi::Wire, fallback::FallbackProvider};
use iced::{
    Element, Fill,
    widget::{button, column, pick_list, row, text_input, toggler},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Scope {
    #[default]
    Chat,
    Delegation,
}
impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Chat => tr("Chat"),
            Self::Delegation => tr("Delegation"),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    provider: String,
    label: String,
    model: String,
    proxy: bool,
}
impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Protocol(Option<Wire>);
impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.map_or(tr("Discover automatically"), Wire::as_str))
    }
}

#[derive(Default)]
pub(crate) struct Draft {
    scope: Scope,
    endpoint: Option<Endpoint>,
    model: String,
    group: String,
    wire: Protocol,
    error: Option<String>,
}

#[derive(Clone)]
pub(crate) enum Action {
    Scope(Scope),
    Endpoint(Endpoint),
    Model(String),
    Group(String),
    Protocol(Protocol),
    Inherit(bool),
    Add,
    Remove(usize),
    Move(usize, bool),
}

fn choices(app: &Mercury) -> Vec<Endpoint> {
    let current = Endpoint {
        provider: "chat".into(),
        label: tr("Current chat endpoint").into(),
        model: app.config.model.clone(),
        proxy: app.config.kind == ProviderKind::CliProxyApi,
    };
    std::iter::once(current)
        .chain(app.models.endpoints.iter().map(|endpoint| Endpoint {
            provider: format!("endpoint:{}", endpoint.id),
            label: endpoint.name.clone(),
            model: endpoint.model.clone(),
            proxy: endpoint.kind == ProviderKind::CliProxyApi,
        }))
        .collect()
}

pub(super) fn update(app: &mut Mercury, action: Action) {
    let draft = &mut app.models.fallback;
    draft.error = None;
    let settings = &app.profile_settings.saved;
    let delegation = draft.scope == Scope::Delegation;
    let original = if delegation {
        settings.delegation_fallback_providers.clone()
    } else {
        settings.fallback_providers.clone()
    };
    let mut routes = original.clone().unwrap_or_default();
    let mut configured = true;
    match action {
        Action::Scope(scope) => {
            draft.scope = scope;
            return;
        }
        Action::Endpoint(endpoint) => {
            draft.model = endpoint.model.clone();
            draft.endpoint = Some(endpoint);
            draft.group.clear();
            draft.wire = Protocol::default();
            return;
        }
        Action::Model(model) => {
            draft.model = model;
            return;
        }
        Action::Group(group) => {
            draft.group = group;
            return;
        }
        Action::Protocol(wire) => {
            draft.wire = wire;
            return;
        }
        Action::Inherit(inherit) if delegation => configured = !inherit,
        Action::Add => {
            let Some(endpoint) = &draft.endpoint else {
                return;
            };
            routes.push(FallbackProvider {
                provider: endpoint.provider.clone(),
                model: draft.model.trim().into(),
                provider_group: (endpoint.proxy && !draft.group.trim().is_empty())
                    .then(|| draft.group.trim().into()),
                api_mode: if endpoint.proxy { draft.wire.0 } else { None },
                base_url: None,
            });
        }
        Action::Remove(index) if index < routes.len() => {
            routes.remove(index);
        }
        Action::Move(index, up) if index < routes.len() => {
            let target = if up {
                index.saturating_sub(1)
            } else {
                (index + 1).min(routes.len() - 1)
            };
            routes.swap(index, target);
        }
        _ => return,
    }
    let new = configured.then_some(routes);
    if new == original {
        return;
    }
    let Some(library) = &app.library else {
        draft.error = Some(tr("Profile settings are unavailable").into());
        return;
    };
    let field = if delegation {
        "delegation_fallback_providers"
    } else {
        "fallback_providers"
    };
    let mut changes = serde_json::Map::new();
    changes.insert(field.into(), serde_json::json!(new));
    match mercury_engine::settings::ProfileSettings::update(library, &changes) {
        Ok(saved) => app.profile_settings.saved = saved,
        Err(error) => draft.error = Some(error.to_string()),
    }
}

fn message(action: Action) -> Message {
    Message::Models(ModelAction::Fallback(action))
}

pub(crate) fn view(app: &Mercury) -> Element<'_, Message> {
    let draft = &app.models.fallback;
    let settings = &app.profile_settings.saved;
    let delegation = draft.scope == Scope::Delegation;
    let inherit = delegation && settings.delegation_fallback_providers.is_none();
    let routes = if delegation {
        settings
            .delegation_fallback_providers
            .as_deref()
            .unwrap_or_default()
    } else {
        settings.fallback_providers.as_deref().unwrap_or_default()
    };
    let available = choices(app);
    let running = app.running;
    let mut ui = column![
        row![
            text(tr("Provider fallbacks")).size(14).width(Fill),
            pick_list(
                [Scope::Chat, Scope::Delegation],
                Some(draft.scope),
                |scope| message(Action::Scope(scope))
            )
            .text_size(12)
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center)
    ]
    .spacing(8);
    if delegation {
        let toggle = toggler(inherit).label(tr("Use the chat fallback chain"));
        ui = ui.push(if running {
            toggle
        } else {
            toggle.on_toggle(|inherit| message(Action::Inherit(inherit)))
        });
    }
    if let Some(error) = &draft.error {
        ui = ui.push(text(error).size(12));
    }
    if inherit {
        return ui.into();
    }
    for (index, route) in routes.iter().enumerate() {
        let endpoint = available
            .iter()
            .find(|endpoint| endpoint.provider == route.provider)
            .map_or(route.provider.as_str(), |endpoint| endpoint.label.as_str());
        let mut label = format!("{} · {}", endpoint, route.model);
        if let Some(group) = &route.provider_group {
            label.push_str(&format!(" · {group}"));
        }
        if let Some(wire) = route.api_mode {
            label.push_str(&format!(" · {wire}"));
        }
        ui = ui.push(
            row![
                text(label).size(12).width(Fill),
                button(text(tr("Up")).size(12))
                    .style(button::text)
                    .on_press_maybe(
                        (!running && index > 0).then_some(message(Action::Move(index, true)))
                    ),
                button(text(tr("Down")).size(12))
                    .style(button::text)
                    .on_press_maybe(
                        (!running && index + 1 < routes.len())
                            .then_some(message(Action::Move(index, false)))
                    ),
                button(text(tr("Remove")).size(12))
                    .style(button::text)
                    .on_press_maybe((!running).then_some(message(Action::Remove(index)))),
            ]
            .spacing(5)
            .align_y(iced::Alignment::Center),
        );
    }
    ui = ui.push(
        row![
            pick_list(available, draft.endpoint.clone(), |endpoint| message(
                Action::Endpoint(endpoint)
            ))
            .placeholder(tr("Choose endpoint"))
            .text_size(12),
            editable(
                text_input(tr("Model ID"), &draft.model).size(12).padding(7),
                (!running).then_some(|model| message(Action::Model(model)))
            ),
        ]
        .spacing(8),
    );
    if draft
        .endpoint
        .as_ref()
        .is_some_and(|endpoint| endpoint.proxy)
    {
        let wires: Vec<_> = std::iter::once(Protocol(None))
            .chain(Wire::ALL.map(|wire| Protocol(Some(wire))))
            .collect();
        ui = ui.push(
            row![
                editable(
                    text_input(tr("Provider group (optional)"), &draft.group).size(12).padding(7),
                    (!running).then_some(|group| message(Action::Group(group)))
                ),
                pick_list(wires, Some(draft.wire), |wire| message(Action::Protocol(
                    wire
                )))
                .text_size(12),
            ]
            .spacing(8),
        );
    }
    ui.push(
        button(text(tr("Add fallback")).size(12))
            .style(button::secondary)
            .on_press_maybe(
                (!running && draft.endpoint.is_some() && !draft.model.trim().is_empty())
                    .then_some(message(Action::Add)),
            ),
    )
    .into()
}

#[cfg(test)]
#[test]
fn delegation_fallback_edits_are_bound_to_the_opened_profile() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let registry = app.library.as_ref().unwrap().registry().unwrap();
        let home = registry.create_profile("work").unwrap().path;
        app.library = Some(mercury_library::Library::open(&home).unwrap());
        update(&mut app, Action::Scope(Scope::Delegation));
        update(&mut app, Action::Inherit(false));
        let settings = mercury_engine::settings::ProfileSettings::load(&home).unwrap();
        assert_eq!(settings.delegation_fallback_providers, Some(Vec::new()));
        registry.delete_profile("work").unwrap();
        registry.create_profile("work").unwrap();
        update(&mut app, Action::Inherit(true));
        assert!(app.models.fallback.error.as_deref().unwrap().contains("created again"));
        assert!(!home.join("agent-settings.json").exists());
    });
}
