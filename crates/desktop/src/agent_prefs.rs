//! Another agent's Model, Voice and Providers, edited on its agent page (agent-settings): each
//! change writes that agent's own files (desktop-preferences.json, voice-settings.json and its
//! sealed providers store), the same ones its window reads when it starts. Upstream edits them
//! through the agent's backend; here no other agent's process is needed, as the files are local.
//! This window's own model, voice and keys are never touched.
use crate::i18n::tr;
use super::{Message, Preferences, credential_files, settings, ui, voice};
use crate::appearance::text;
use mercury_engine::{Config, credentials::{EndpointProfile, EndpointStore}, portal};
use iced::{Alignment, Element, Fill, widget::{Space, button, column, container, row, scrollable, slider, text_input}};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(super) enum Action {
    /// Nous Portal (`None`) or one of the agent's saved endpoints.
    Route(Option<String>),
    ModelId(String),
    SaveModel,
    AutoRead(bool),
    WakeWord(bool),
    Speed(f32),
    Locale(String),
    FormName(String),
    FormUrl(String),
    FormModel(String),
    FormKey(String),
    Add,
    Remove(String),
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // These fields can contain credentials before validation.
            Self::FormKey(_) => f.write_str("FormKey(..)"),
            Self::FormUrl(_) => f.write_str("FormUrl(..)"),
            Self::Route(id) => write!(f, "Route({id:?})"),
            Self::ModelId(v) | Self::Locale(v) | Self::FormName(v) | Self::FormModel(v) | Self::Remove(v) => write!(f, "{v:?}"),
            Self::SaveModel => f.write_str("SaveModel"), Self::Add => f.write_str("Add"),
            Self::AutoRead(on) | Self::WakeWord(on) => write!(f, "{on}"),
            Self::Speed(speed) => write!(f, "Speed({speed})"),
        }
    }
}

#[derive(Default)]
struct Form { name: String, base_url: String, model: String, key: String }

pub(super) struct State {
    root: PathBuf,
    model: Preferences,
    model_draft: String,
    voice: voice::Preferences,
    endpoints: Vec<EndpointProfile>,
    form: Form,
    note: Option<String>,
    error: Option<String>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> { serde_json::from_slice(&std::fs::read(path).ok()?).ok() }

fn select_portal(saved: &mut Preferences) {
    if !portal::is_portal(&saved.base_url) || saved.endpoint.is_some() {
        saved.model = portal::AUTO_MODEL.into();
    }
    saved.base_url = portal::INFERENCE.into();
    saved.kind = Default::default();
    saved.endpoint = None;
}

impl State {
    pub(super) fn load(root: &Path) -> Self {
        let model: Preferences = read(&root.join("desktop-preferences.json")).unwrap_or_default();
        let voice = read::<voice::Preferences>(&root.join("voice-settings.json"))
            .filter(|p| p.speed.is_finite() && (0.5..=2.0).contains(&p.speed) && p.locale.len() <= 64).unwrap_or_default();
        let mut state = Self { root: root.to_path_buf(), model_draft: model.model.clone(), model, voice, endpoints: Vec::new(), form: Form::default(), note: None, error: None };
        state.reload_endpoints();
        state
    }
    fn store(&self) -> Result<EndpointStore, String> { EndpointStore::open(&self.root.join("providers")).map_err(|e| format!("{e:#}")) }
    fn reload_endpoints(&mut self) {
        match self.store().and_then(|store| store.list().map_err(|e| format!("{e:#}"))) {
            Ok(list) => self.endpoints = list,
            Err(error) => self.error = Some(error),
        }
    }
    fn save_model(&mut self, edit: impl FnOnce(&mut Preferences)) {
        let result = Preferences::update_at(&self.root.join("desktop-preferences.json"), edit).map(|saved| {
            self.model_draft.clone_from(&saved.model);
            self.model = saved;
        });
        self.done(result, tr("Model saved."));
    }

    fn save_voice(&mut self, edit: impl FnOnce(&mut voice::Preferences)) {
        let result = credential_files::update_json(&self.root.join("voice-settings.json"), edit)
            .map(|saved| self.voice = saved);
        self.done(result, tr("Voice saved."));
    }
    fn done(&mut self, result: Result<(), String>, note: &str) {
        (self.note, self.error) = match result { Ok(()) => (Some(note.into()), None), Err(error) => (None, Some(error)) };
    }
}

pub(super) fn update(state: &mut State, action: Action) {
    match action {
        Action::Route(None) => state.save_model(select_portal),
        Action::Route(Some(id)) => {
            let Some(endpoint) = state.endpoints.iter().find(|e| e.id == id).cloned() else { return };
            state.save_model(|saved| {
                saved.base_url = endpoint.base_url;
                saved.model = endpoint.model;
                saved.kind = endpoint.kind;
                saved.endpoint = Some(id);
            });
        }
        Action::ModelId(value) => state.model_draft = value,
        Action::SaveModel => {
            let id = state.model_draft.trim();
            if id.is_empty() { state.error = Some(tr("Enter a model ID.").into()); return; }
            let id = id.to_owned();
            state.save_model(|saved| saved.model = id);
        }
        Action::AutoRead(on) => state.save_voice(|saved| saved.auto_read = on),
        Action::WakeWord(on) => state.save_voice(|saved| saved.wake_word = on),
        Action::Speed(speed) => state.save_voice(|saved| saved.speed = (speed * 10.0).round() / 10.0),
        Action::Locale(locale) => if locale.len() <= 64 { state.save_voice(|saved| saved.locale = locale); },
        Action::FormName(v) => state.form.name = v,
        Action::FormUrl(v) => state.form.base_url = v,
        Action::FormModel(v) => state.form.model = v,
        Action::FormKey(v) => state.form.key = v,
        Action::Add => {
            let form = std::mem::take(&mut state.form);
            let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: form.base_url.trim().into(), model: form.model.trim().into(), api_key: form.key.trim().into() };
            let saved = state.store().and_then(|store| store.save(None, form.name.trim(), &config).map_err(|e| format!("{e:#}")));
            match saved {
                Ok(endpoint) => { state.note = Some(crate::tr_format!("{} saved.", "已保存 {}。", "已儲存 {}。", endpoint.name)); state.error = None; state.reload_endpoints(); }
                // Keep what was typed, except the key, so a fix is one field away.
                Err(error) => { state.error = Some(error); state.form = Form { key: String::new(), ..form }; }
            }
        }
        Action::Remove(id) => {
            match state.store().and_then(|store| store.remove(&id).map_err(|e| format!("{e:#}"))) {
                Ok(()) => {
                    state.reload_endpoints();
                    state.note = Some(tr("Endpoint removed.").into());
                    // An agent left pointing at a removed endpoint goes back to Nous Portal.
                    let path = state.root.join("desktop-preferences.json");
                    if let Some(saved) = read::<Preferences>(&path) && saved.endpoint.as_deref() == Some(id.as_str()) {
                        state.save_model(|saved| {
                            if saved.endpoint.as_deref() == Some(id.as_str()) { select_portal(saved); }
                        });
                    }
                }
                Err(error) => state.error = Some(error),
            }
        }
    }
}

fn act(action: Action) -> Message { Message::Profile(super::profiles::Action::Prefs(action)) }

fn status<'a>(state: &'a State, dark: bool) -> Option<Element<'a, Message>> {
    use super::portal_shell::roles;
    state.error.as_ref().map(|e| text(e.clone()).size(13).color(roles::danger(dark)).into())
        .or_else(|| state.note.as_ref().map(|n| text(n.clone()).size(13).color(roles::ink(dark, 0.55)).into()))
}

fn field<'a>(placeholder: &'a str, value: &'a str, on: fn(String) -> Action) -> text_input::TextInput<'a, Message> {
    text_input(placeholder, value).on_input(move |v| act(on(v))).size(13).padding([7, 10])
}

pub(super) fn model_view(state: &State, dark: bool) -> Element<'_, Message> {
    use super::portal_shell::roles;
    let choice = |label: String, detail: String, chosen: bool, action: Action| -> Element<'_, Message> {
        button(row![
            { let mark: Element<'_, Message> = if chosen { ui::icon("check", 14, roles::ink(dark, 0.8)).into() } else { Space::new().width(14).into() }; mark },
            column![text(label).size(13).font(ui::medium()), text(detail).size(12).color(roles::ink(dark, 0.5))].spacing(2).width(Fill),
        ].spacing(10).align_y(Alignment::Center)).width(Fill).padding([8, 12]).on_press(act(action))
            .style(move |_, s| button::Style { background: Some(roles::ink(dark, if chosen { 0.08 } else if matches!(s, button::Status::Hovered) { 0.05 } else { 0.0 }).into()),
                text_color: roles::ink(dark, 0.95), border: iced::Border { radius: 4.0.into(), ..Default::default() }, ..Default::default() }).into()
    };
    let mut routes = column![choice("Nous Portal".into(), tr("Signed in through Nous; billed to its account").into(), state.model.endpoint.is_none() && portal::is_portal(&state.model.base_url), Action::Route(None))].spacing(4);
    for endpoint in &state.endpoints {
        routes = routes.push(choice(endpoint.name.clone(), format!("{} · {}", ui::short(&endpoint.base_url, 48), if endpoint.has_key { tr("key saved") } else { tr("no key") }),
            state.model.endpoint.as_deref() == Some(endpoint.id.as_str()), Action::Route(Some(endpoint.id.clone()))));
    }
    let model_row = row![crate::wayland::ime_input(field(tr("Model ID"), &state.model_draft, Action::ModelId).on_submit(act(Action::SaveModel)).width(Fill)),
        button(text(tr("Save")).size(12)).padding([7, 14]).on_press(act(Action::SaveModel))].spacing(8).align_y(Alignment::Center);
    let mut body = column![
        settings::card(vec![settings::card_row_stacked(tr("Provider"), tr("Where this agent's chats are sent."), routes.into(), dark)], dark),
        settings::card(vec![settings::card_row_stacked(tr("Model"), tr("The model ID it asks that provider for."), model_row.into(), dark)], dark),
    ].spacing(16);
    if let Some(line) = status(state, dark) { body = body.push(line); }
    scrollable(body).height(Fill).into()
}

pub(super) fn voice_view(state: &State, dark: bool) -> Element<'_, Message> {
    let speed = row![slider(0.5..=2.0, state.voice.speed, |v| act(Action::Speed(v))).step(0.1_f32).width(160), text(format!("{:.1}×", state.voice.speed)).size(12)]
        .spacing(10).align_y(Alignment::Center);
    let mut body = column![settings::card(vec![
        settings::card_row(tr("Read replies aloud"), tr("Speak each reply when it finishes."), settings::switch(state.voice.auto_read, |on| act(Action::AutoRead(on)), dark), dark),
        settings::card_row(tr("Wake word"), tr("Listen for the configured wake phrase while its window is open."), settings::switch(state.voice.wake_word, |on| act(Action::WakeWord(on)), dark), dark),
        settings::card_row(tr("Speaking speed"), tr("How fast replies are read."), speed.into(), dark),
        settings::card_row(tr("Language"), tr("A locale such as en-US. Leave blank to follow the interface language."), field(tr("Interface language"), &state.voice.locale, Action::Locale).width(160).into(), dark),
    ], dark)].spacing(16);
    if let Some(line) = status(state, dark) { body = body.push(line); }
    scrollable(body).height(Fill).into()
}

pub(super) fn providers_view(state: &State, dark: bool) -> Element<'_, Message> {
    use super::portal_shell::roles;
    let mut rows: Vec<Element<'_, Message>> = state.endpoints.iter().map(|endpoint| {
        settings::card_row_owned(endpoint.name.clone(), format!("{} · {}", ui::short(&endpoint.base_url, 56), if endpoint.model.is_empty() { tr("any model") } else { &endpoint.model }),
            button(text(tr("Remove")).size(12)).padding([6, 12]).style(button::danger).on_press(act(Action::Remove(endpoint.id.clone()))).into(), dark)
    }).collect();
    if rows.is_empty() { rows.push(container(text(tr("No custom endpoints yet.")).size(13).color(roles::ink(dark, 0.55))).padding([12, 16]).into()); }
    let form = column![
        row![field(tr("Name"), &state.form.name, Action::FormName).width(Fill), field(tr("Default model (optional)"), &state.form.model, Action::FormModel).width(Fill)].spacing(8),
        field("https://provider.example/v1", &state.form.base_url, Action::FormUrl),
        row![field(tr("API key"), &state.form.key, Action::FormKey).secure(true).width(Fill),
            button(text(tr("Add endpoint")).size(12)).padding([7, 14]).on_press_maybe((!state.form.name.trim().is_empty() && !state.form.base_url.trim().is_empty()).then(|| act(Action::Add)))].spacing(8).align_y(Alignment::Center),
        text(tr("The key is sealed in this agent's own store; this window cannot read it back.")).size(12).color(roles::ink(dark, 0.5)),
    ].spacing(8);
    let mut body = column![settings::card(rows, dark), settings::card(vec![settings::card_row_stacked(tr("Add a custom endpoint"), tr("An OpenAI-compatible or Anthropic API."), form.into(), dark)], dark)].spacing(16);
    if let Some(line) = status(state, dark) { body = body.push(line); }
    body = body.push(Space::new().height(8));
    scrollable(body).height(Fill).into()
}
