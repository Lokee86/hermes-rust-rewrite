use crate::i18n::tr;
use super::{Action as ModelAction, Mercury, Message};
use crate::appearance::text;
use mercury_engine::cliproxyapi::{
    BillingGateway, CliproxyApiOptions, GroupOverride, Wire, valid_group,
};
use iced::{
    Element, Fill,
    widget::{Space, button, column, pick_list, row, text_input},
};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum Action {
    ManagementKey(String),
    BillingUrl(String),
    BillingKey(String),
    EditGroup(String),
    GroupName(String),
    GroupLabel(String),
    GroupPatterns(String),
    GroupWire(WireChoice),
    GroupKey(String),
    SaveGroup,
    RemoveGroup(String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum WireChoice {
    #[default]
    Default,
    Explicit(Wire),
}

impl std::fmt::Display for WireChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => f.write_str(tr("Provider default")),
            Self::Explicit(wire) => wire.fmt(f),
        }
    }
}

#[derive(Default)]
pub(crate) struct GroupDraft {
    name: String,
    label: String,
    patterns: String,
    wire: WireChoice,
    key: String,
}

pub(super) fn update(app: &mut Mercury, action: Action) {
    let settings = Arc::make_mut(app.config.cliproxyapi.get_or_insert_with(Default::default));
    let draft = &mut app.models.cliproxyapi_group;
    let changed = match action {
        Action::ManagementKey(value) => {
            settings.management_api_key = value;
            true
        }
        Action::BillingUrl(value) => {
            if settings
                .billing
                .as_ref()
                .is_some_and(|billing| billing.base_url == value)
            {
                return;
            }
            settings.billing = if value.trim().is_empty() {
                None
            } else {
                Some(BillingGateway {
                    base_url: value,
                    api_key: String::new(),
                })
            };
            for group in settings.groups.values_mut() {
                group.billing_api_key.clear();
            }
            draft.key.clear();
            true
        }
        Action::BillingKey(value) => {
            let Some(billing) = settings.billing.as_mut() else {
                return;
            };
            billing.api_key = value;
            true
        }
        Action::EditGroup(name) => {
            let Some(group) = settings.groups.get(&name) else {
                return;
            };
            *draft = GroupDraft {
                name,
                label: group.display_name.clone(),
                patterns: if group.models.is_empty() {
                    String::new()
                } else {
                    serde_json::to_string(&group.models).expect("model patterns are serializable")
                },
                wire: group
                    .api_mode
                    .map_or(WireChoice::Default, WireChoice::Explicit),
                key: group.billing_api_key.clone(),
            };
            false
        }
        Action::GroupName(value) => {
            if draft.name != value {
                draft.key.clear();
            }
            draft.name = value;
            false
        }
        Action::GroupLabel(value) => {
            draft.label = value;
            false
        }
        Action::GroupPatterns(value) => {
            draft.patterns = value;
            false
        }
        Action::GroupWire(value) => {
            draft.wire = value;
            false
        }
        Action::GroupKey(value) => {
            draft.key = value;
            false
        }
        Action::SaveGroup => {
            let result = (|| -> anyhow::Result<GroupOverride> {
                anyhow::ensure!(
                    valid_group(&draft.name),
                    tr("Use lowercase letters, numbers and hyphens in the group ID")
                );
                anyhow::ensure!(
                    settings.groups.len() < 32 || settings.groups.contains_key(&draft.name),
                    tr("Use up to 32 CLIProxyAPI group overrides")
                );
                let models = if draft.patterns.trim().is_empty() {
                    Vec::new()
                } else {
                    serde_json::from_str(&draft.patterns).map_err(|_| {
                        anyhow::anyhow!(tr("Enter the model patterns as a JSON list of strings"))
                    })?
                };
                let group = GroupOverride {
                    models,
                    display_name: draft.label.trim().to_owned(),
                    api_mode: match draft.wire {
                        WireChoice::Default => None,
                        WireChoice::Explicit(wire) => Some(wire),
                    },
                    billing_api_key: draft.key.trim().to_owned(),
                };
                group.validate()?;
                Ok(group)
            })();
            match result {
                Ok(group) => {
                    settings.groups.insert(draft.name.clone(), group);
                    *draft = GroupDraft::default();
                    true
                }
                Err(error) => {
                    app.models.error = Some(error.to_string());
                    false
                }
            }
        }
        Action::RemoveGroup(name) => {
            if draft.name == name {
                *draft = GroupDraft::default();
            }
            settings.groups.remove(&name).is_some()
        }
    };
    if changed {
        app.models.invalidate();
    }
}

fn event(action: Action) -> Message {
    Message::Models(ModelAction::CliproxyApi(action))
}

fn field<'a>(
    label: &'static str,
    hint: &'static str,
    value: &'a str,
    secure: bool,
    running: bool,
    action: fn(String) -> Action,
) -> Element<'a, Message> {
    let input = text_input(hint, value)
        .secure(secure)
        .padding(9)
        .size(13);
    let input = crate::focus_order::editable(input, (!running).then_some(move |value| event(action(value))));
    column![text(label).size(12), input].spacing(5).into()
}

pub(crate) fn view(app: &Mercury) -> Element<'_, Message> {
    static EMPTY: std::sync::LazyLock<CliproxyApiOptions> =
        std::sync::LazyLock::new(Default::default);
    let options = app.config.cliproxyapi.as_deref().unwrap_or(&EMPTY);
    let running = app.running;
    let mut ui = column![
        field(
            tr("Management key"),
            tr("Optional"),
            &options.management_api_key,
            true,
            running,
            Action::ManagementKey
        ),
        field(
            tr("Billing gateway URL"),
            "https://gateway.example/v1",
            options
                .billing
                .as_ref()
                .map_or("", |billing| &billing.base_url),
            false,
            running,
            Action::BillingUrl
        ),
    ]
    .spacing(8);
    if let Some(billing) = &options.billing {
        ui = ui.push(field(
            tr("Billing gateway key"),
            tr("Required for the billing gateway"),
            &billing.api_key,
            true,
            running,
            Action::BillingKey,
        ));
    }
    ui = ui.push(text(tr("Group overrides")).size(14));
    for (name, group) in &options.groups {
        let label = if group.display_name.is_empty() {
            name.clone()
        } else {
            format!("{} ({name})", group.display_name)
        };
        ui = ui.push(
            row![
                text(label).size(12),
                Space::new().width(Fill),
                button(text(tr("Edit")).size(12))
                    .style(button::secondary)
                    .on_press_maybe((!running).then(|| event(Action::EditGroup(name.clone())))),
                button(text(tr("Remove")).size(12))
                    .style(button::text)
                    .on_press_maybe((!running).then(|| event(Action::RemoveGroup(name.clone())))),
            ]
            .spacing(5),
        );
    }
    let draft = &app.models.cliproxyapi_group;
    ui = ui
        .push(
            row![
                field(
                    tr("Group ID"),
                    "xai",
                    &draft.name,
                    false,
                    running,
                    Action::GroupName
                ),
                field(
                    tr("Display name"),
                    tr("Optional"),
                    &draft.label,
                    false,
                    running,
                    Action::GroupLabel
                ),
            ]
            .spacing(8),
        )
        .push(field(
            tr("Model patterns"),
            r#"["grok-*"]"#,
            &draft.patterns,
            false,
            running,
            Action::GroupPatterns,
        ));
    let choices: Vec<_> = std::iter::once(WireChoice::Default)
        .chain(Wire::ALL.map(WireChoice::Explicit))
        .collect();
    ui = ui.push(
        row![
            text(tr("Protocol")).size(12),
            pick_list(choices, Some(draft.wire), |wire| event(Action::GroupWire(
                wire
            )))
            .text_size(12)
            .padding(7),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
    );
    if options.billing.is_some() {
        ui = ui.push(field(
            tr("Group billing key"),
            tr("Uses the gateway key when blank"),
            &draft.key,
            true,
            running,
            Action::GroupKey,
        ));
    }
    ui.push(
        button(text(tr("Apply group override")).size(12))
            .style(button::secondary)
            .on_press_maybe(
                (!running && !draft.name.is_empty()).then_some(event(Action::SaveGroup)),
            ),
    )
    .into()
}
