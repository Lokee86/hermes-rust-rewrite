//! Port of composer/reasoning-pill.tsx and shell/model-edit-submenu.tsx.
use crate::i18n::tr;
use super::{Mercury,Message,Screen,appearance::text,ui};
use iced::{Alignment,Border,Element,Fill,Rectangle,Task,advanced::widget::{self,Id,Operation,operation::Outcome},keyboard,widget::{Space,button,column,container,mouse_area,opaque,pin,row,rule,stack,toggler}};
pub(super) const TRIGGER:&str="composer.reasoning";
pub(super) const LEVELS:[(&str,&str);7]=[("minimal","Minimal"),("low","Low"),("medium","Medium"),("high","High"),("xhigh","Extra High"),("max","Max"),("ultra","Ultra")];

#[derive(Clone)]
pub(super) enum Action{Open,Anchor(String,Option<Rectangle>),Close,Pick(&'static str),Toggle,Fast}
#[derive(Default)]
pub(super) struct State{pub anchor:Option<Rectangle>,cursor:usize}
pub(super) fn effective(app:&Mercury)->&str{
    let effort = match app.chat.held.option("reasoning_effort") {
        Some(value) => value.as_str(),
        None => app.composer_options().reasoning_effort.as_deref(),
    };
    effort.unwrap_or(
        if app.composer_config().kind == mercury_engine::ProviderKind::CliProxyApi { "default" } else { "medium" }
    )
}
pub(super) fn short(effort:Option<&str>)->&'static str{
    match effort.unwrap_or("medium"){"default"=>tr("Default"),"none"=>tr("Off"),"minimal"=>tr("Min"),"low"=>tr("Low"),"high"=>tr("High"),"xhigh"=>tr("XHigh"),"max"=>tr("Max"),"ultra"=>tr("Ultra→Max"),"persistent"=>tr("Persistent"),_=>tr("Med")}
}
pub(super) fn label(app: &Mercury) -> &str {
    if !app.chat.is_remote() { return tr(app.models.reasoning_label(app.config.kind)); }
    let effort = effective(app);
    if app.composer_config().kind == mercury_engine::ProviderKind::CliProxyApi && effort == "ultra" {
        tr("Ultra")
    } else {
        short(Some(effort))
    }
}
/// An unavailable channel route offers no level: its saved endpoint cannot run one. Otherwise
/// the effective route's own catalog entry decides, which `composer_model` reads under the
/// route's group, so a same-ID entry from another group cannot lend it the control.
pub(super) fn supports(app:&Mercury)->bool{
    if app.channel_model().is_some_and(|channel|!channel.available) { return false; }
    app.composer_model().is_some_and(|m|m.supports("reasoning")||m.supports("reasoning_effort"))
}
fn fast(app:&Mercury)->bool{app.composer_model().is_some_and(|m|m.supports("service_tier"))}
pub(super) fn fast_enabled(app: &Mercury) -> bool {
    app.chat.held.option("fast").and_then(serde_json::Value::as_bool).unwrap_or(app.composer_options().fast)
}
fn allows_off(app:&Mercury)->bool{
    if let Some(model) = app.composer_model()
        && !model.reasoning_efforts.is_empty() {
        return model.reasoning_efforts.iter().any(|level| level == "none");
    }
    !app.composer_config().model.rsplit('/').next().unwrap_or_default().starts_with("gpt-6.1-sol")
}
pub(super) fn persistent(app: &Mercury, model: &mercury_engine::models::Model) -> bool {
    if app.chat.is_remote() {
        return app.channel_model().is_none() && app.chat.remote_direct_codex
            && mercury_engine::models::persistent_model(model);
    }
    mercury_engine::models::supports_persistent_reasoning(&app.composer_config(), model)
}

pub(super) fn remote_level(app: &Mercury, level: &str) -> bool {
    supports(app) && ((level == "none" && allows_off(app)) || levels(app).iter().any(|(id, _)| *id == level))
}

fn levels(app:&Mercury)->Vec<(&'static str, &'static str)> {
    let model = app.composer_model();
    let advertised = model.as_deref().map(|model| model.reasoning_efforts.as_slice()).unwrap_or_default();
    let mut levels = Vec::new();
    if app.composer_config().kind == mercury_engine::ProviderKind::CliProxyApi {
        levels.push(("default", tr("Default")));
    }
    levels.extend(LEVELS.into_iter().filter(|(wire, _)| advertised.is_empty() || advertised.iter().any(|level| level == wire)));
    if model.as_deref().is_some_and(|model| persistent(app, model)) {
        levels.push(("persistent", tr("Persistent")));
    }
    levels
}
/// Which model the open menu belongs to: a pick made for another model or group is dropped.
pub(super) fn key(app: &Mercury) -> String {
    let config = app.composer_config();
    format!("{}\n{}\n{}\n{}", app.run_id, config.base_url, config.model,
        app.composer_options().provider_group.as_deref().unwrap_or_default())
}
struct FindTrigger(Option<Rectangle>);
impl Operation<Option<Rectangle>> for FindTrigger{
    fn traverse(&mut self,f:&mut dyn FnMut(&mut dyn Operation<Option<Rectangle>>)){f(self)}
    fn container(&mut self,id:Option<&Id>,bounds:Rectangle){if id==Some(&Id::new(TRIGGER)){self.0=Some(bounds);}}
    fn finish(&self)->Outcome<Option<Rectangle>>{Outcome::Some(self.0)}
}
pub(super) fn apply_remote(app: &mut Mercury, changes: serde_json::Value) -> Task<Message> {
    let changes = changes.as_object().cloned().unwrap_or_default();
    if app.running { app.hold_remote_settings(changes) } else { app.sync_selected_settings(Some(changes)) }
}

pub(super) fn update(app:&mut Mercury,action:Action)->Task<Message>{
    match action{
        Action::Open if app.screen==Screen::Chat && supports(app)=>{
            if app.reasoning.anchor.is_some(){return update(app,Action::Close);}
            let key=key(app);
            return widget::operate(FindTrigger(None)).map(move|bounds|Message::Reasoning(Action::Anchor(key.clone(),bounds)));
        }
        Action::Anchor(expected,bounds) if expected==key(app) && app.screen==Screen::Chat=>{
            app.reasoning.anchor=bounds;app.reasoning.cursor=levels(app).iter().position(|(v,_)|*v==effective(app)).unwrap_or(0);
        }
        Action::Close=>{app.reasoning.anchor=None;return iced::widget::operation::focus(super::COMPOSER_ID);}
        Action::Toggle if allows_off(app)=>{
            let value=if effective(app)=="none"{
                if app.composer_config().kind == mercury_engine::ProviderKind::CliProxyApi { "default" } else { "medium" }
            }else{"none"};
            return update(app,Action::Pick(value));
        }
        action @ (Action::Pick(_)|Action::Fast) if supports(app) && app.reasoning.anchor.is_some()=>{
            let mut desired = app.composer_options().clone();
            let changes = if let Action::Pick(level) = action {
                let choices = levels(app);
                if !(level == "none" && allows_off(app)) && !choices.iter().any(|(value, _)| *value == level) {
                    return Task::none();
                }
                desired.reasoning_effort = (level != "default").then(|| level.into());
                desired.reasoning_object = app.composer_model().is_some_and(|model| model.supports("reasoning"));
                app.reasoning.cursor = choices.iter().position(|(value, _)| *value == level).unwrap_or(0);
                serde_json::json!({
                    "reasoning_effort": desired.reasoning_effort,
                    "reasoning_object": desired.reasoning_object,
                })
            } else if fast(app) {
                desired.fast = !fast_enabled(app);
                serde_json::json!({ "fast": desired.fast })
            } else {
                return Task::none();
            };
            if app.chat.is_remote() {
                return apply_remote(app, changes);
            }
            let old = std::mem::replace(&mut app.models.options, desired);
            if let Err(error)=app.models.save_options(&app.config){
                app.models.options=old;app.error(error);
            }else{app.models.reasoning=app.models.options.reasoning_effort.clone().unwrap_or_default();}
        }
        _=>{}
    }Task::none()
}
pub(super) fn keyboard(app:&mut Mercury,event:&keyboard::Event)->Option<Task<Message>>{
    if app.reasoning.anchor.is_none(){return None}
    if let keyboard::Event::KeyPressed{key:keyboard::Key::Named(k),..}=event{
        use keyboard::key::Named;
        if matches!(k, Named::Escape | Named::Tab) {
            return Some(update(app, Action::Close));
        }
        let choices=levels(app);
        let Some(last) = choices.len().checked_sub(1) else { return Some(Task::none()); };
        let index=app.reasoning.cursor.min(last);
        match k{
            Named::ArrowDown=>app.reasoning.cursor=(index+1)%choices.len(),
            Named::ArrowUp=>app.reasoning.cursor=(index+choices.len()-1)%choices.len(),
            Named::Home=>app.reasoning.cursor=0,Named::End=>app.reasoning.cursor=last,
            Named::Enter|Named::Space=>return Some(update(app,Action::Pick(choices[index].0))),
            _=>{}
        }
    }Some(Task::none())
}

fn effort_style(p: ui::Palette, index: usize, cursor: usize, status: button::Status) -> button::Style {
    let highlighted = index == cursor || matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: highlighted.then_some(p.secondary.into()),
        text_color: p.foreground,
        border: Border { radius: 3.into(), ..Default::default() },
        ..Default::default()
    }
}

/// `below`: open under the trigger (the HUD's composer sits at the top of its band).
pub(super) fn overlay(app:&Mercury,bounds:Rectangle,below:bool)->Element<'_,Message>{
    let p=ui::palette(app.dark);let picked=effective(app);
    let mut items=column![text(tr("Options")).size(11).color(p.muted)].padding(6).spacing(1);
    if allows_off(app){
        items=items.push(row![text(tr("Thinking")).size(13).width(Fill),toggler(picked!="none").size(17).on_toggle(|_|Message::Reasoning(Action::Toggle))].align_y(Alignment::Center).height(27).padding([0,5]));
    }
    if fast(app){
        items=items.push(row![text(tr("Fast")).size(13).width(Fill),toggler(fast_enabled(app)).size(17).on_toggle(|_|Message::Reasoning(Action::Fast))].align_y(Alignment::Center).height(27).padding([0,5]));
    }
    items=items.push(rule::horizontal(1)).push(text(tr("Effort")).size(11).color(p.muted));
    let choices=levels(app);
    let cursor = app.reasoning.cursor;
    for (index,(id,label)) in choices.iter().enumerate(){
        let selected=picked==*id;
        let title=if selected && *id=="ultra" && app.composer_config().kind != mercury_engine::ProviderKind::CliProxyApi{tr("Ultra (sends Max on this route)")}else{tr(label)};
        let item=row![text(if selected{"●"}else{""}).size(9).width(13),text(title).size(13),Space::new().width(Fill)].align_y(Alignment::Center);
        items=items.push(button(item).height(26).width(Fill).padding([2,5]).on_press(Message::Reasoning(Action::Pick(id)))
            .style(move |_, status| effort_style(p, index, cursor, status)));
    }
    let height=12.+14.+(if allows_off(app){28.}else{0.})+(if fast(app){28.}else{0.})+1.+15.+choices.len() as f32*27.+5.;
    let panel=container(items).width(208).style(move |_|container::Style{background:Some(p.card.into()),text_color:Some(p.foreground),border:Border{radius:6.into(),width:1.,color:p.border},..Default::default()});
    stack![
        mouse_area(Space::new().width(Fill).height(Fill)).on_press(Message::Reasoning(Action::Close)),
        pin(opaque(panel)).x((bounds.x+bounds.width-208.).max(4.)).y(if below {bounds.y+bounds.height+6.} else {(bounds.y-height-8.).max(4.)})
    ].width(Fill).height(Fill).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_engine::{ProviderKind, models::Model};

    #[test]
    fn the_effort_style_highlights_keyboard_focus_hover_and_press() {
        let p = ui::palette(true);
        let resting = effort_style(p, 0, 1, button::Status::Active);
        assert_eq!(resting.background, None);
        assert_eq!(resting.text_color, p.foreground);
        assert_eq!(resting.border.radius, 3.into());
        for (index, status) in [(1, button::Status::Active), (0, button::Status::Hovered), (0, button::Status::Pressed)] {
            assert_eq!(effort_style(p, index, 1, status).background, Some(p.secondary.into()));
        }
    }

    #[test]
    fn reasoning_menu_keyboard_wraps_and_applies_the_selected_effort() {
        use keyboard::key::Named;
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.config.kind = ProviderKind::Auto;
            app.config.base_url = "http://127.0.0.1:1/v1".into();
            app.config.model = "reasoning-model".into();
            app.models.catalog = vec![Model {
                id: app.config.model.clone(),
                supported_parameters: vec!["reasoning_effort".into()],
                reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
                ..Default::default()
            }];
            app.reasoning.anchor = Some(Rectangle::default());
            let press = |app: &mut Mercury, named| {
                let key = keyboard::Key::Named(named);
                assert!(keyboard(app, &keyboard::Event::KeyPressed {
                    key: key.clone(), modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
                    location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                    text: None, repeat: false,
                }).is_some());
            };
            for (key, index) in [
                (Named::ArrowUp, 2), (Named::ArrowDown, 0), (Named::ArrowDown, 1),
                (Named::End, 2), (Named::Home, 0),
            ] {
                press(&mut app, key);
                assert_eq!(app.reasoning.cursor, index, "{key:?}");
            }
            press(&mut app, Named::Enter);
            assert_eq!(effective(&app), "low");
            press(&mut app, Named::ArrowDown);
            press(&mut app, Named::Space);
            assert_eq!(effective(&app), "medium");
            app.reasoning.cursor = usize::MAX;
            press(&mut app, Named::ArrowDown);
            assert_eq!(app.reasoning.cursor, 0);
            press(&mut app, Named::Tab);
            assert!(app.reasoning.anchor.is_none());
        });
    }

    #[test]
    fn the_menu_uses_catalog_efforts_and_checks_the_current_chat_before_applying() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.config.kind = ProviderKind::Auto;
            app.config.base_url = "http://127.0.0.1:1/v1".into();
            app.config.model = "reasoning-model".into();
            app.models.catalog = vec![Model {
                id: app.config.model.clone(),
                supported_parameters: vec!["reasoning".into()],
                reasoning_efforts: vec!["high".into()],
                ..Default::default()
            }];
            assert_eq!(effective(&app), "medium");
            assert_eq!(levels(&app), [("high", "High")]);
            app.screen = Screen::Provider;
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Open)).is_none());
            app.screen = Screen::Chat;
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Open)).is_some());
            app.models.catalog[0].supported_parameters.clear();
            assert!(iced_runtime::task::into_stream(update(&mut app, Action::Open)).is_none());
            app.models.catalog[0].supported_parameters.push("reasoning".into());
            assert!(!allows_off(&app));
            assert!(!fast(&app));
            let key_before_group = key(&app);
            app.models.options.provider_group = Some("other".into());
            assert_ne!(key(&app), key_before_group);
            app.models.options.provider_group = None;
            app.run_id += 1;
            assert_ne!(key(&app), key_before_group);
            let _ = update(&mut app, Action::Anchor(key_before_group, Some(Rectangle::default())));
            assert!(app.reasoning.anchor.is_none());

            let _ = update(&mut app, Action::Pick("high"));
            assert!(app.models.options.reasoning_effort.is_none());
            app.reasoning.anchor = Some(Rectangle::default());
            app.running = true;
            let _ = update(&mut app, Action::Pick("high"));
            assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("high"), "a pick during a reply is kept for the next turn");
            app.models.options.reasoning_effort = None;
            app.running = false;
            app.models.catalog[0].supported_parameters.clear();
            let _ = update(&mut app, Action::Pick("high"));
            assert!(app.models.options.reasoning_effort.is_none());
            app.models.catalog[0].supported_parameters.push("reasoning".into());
            let _ = update(&mut app, Action::Fast);
            assert!(!app.models.options.fast);
            let _ = update(&mut app, Action::Toggle);
            assert!(app.models.options.reasoning_effort.is_none());
            let _ = update(&mut app, Action::Pick("none"));
            assert!(app.models.options.reasoning_effort.is_none());

            app.models.catalog[0].reasoning_efforts = vec!["none".into(), "medium".into()];
            let _ = update(&mut app, Action::Pick("ultra"));
            assert!(app.models.options.reasoning_effort.is_none());
            let _ = update(&mut app, Action::Toggle);
            assert_eq!(effective(&app), "none");
            let _ = update(&mut app, Action::Toggle);
            assert_eq!(effective(&app), "medium");
            app.config.kind = ProviderKind::CliProxyApi;
            assert_eq!(levels(&app), [("default", "Default"), ("medium", "Medium")]);
            let _ = update(&mut app, Action::Toggle);
            assert_eq!(effective(&app), "none");
            let _ = update(&mut app, Action::Toggle);
            assert_eq!(effective(&app), "default");

            app.models.catalog[0].reasoning_efforts.clear();
            assert!(allows_off(&app));
            app.config.model = "route/gpt-6.1-sol".into();
            assert!(!allows_off(&app));
        });
    }

    #[test]
    fn reasoning_short_labels_distinguish_every_effort_from_the_fallback() {
        for (effort, label) in [
            ("default", "Default"), ("none", "Off"), ("minimal", "Min"), ("low", "Low"),
            ("medium", "Med"), ("high", "High"), ("xhigh", "XHigh"), ("max", "Max"),
            ("ultra", "Ultra→Max"), ("persistent", "Persistent"), ("unknown", "Med"),
        ] {
            assert_eq!(short(Some(effort)), label, "{effort}");
        }
        assert_eq!(short(None), "Med");
    }

    #[test]
    fn persistent_is_offered_only_on_a_direct_codex_astra_route() {
        use mercury_engine::models::Model;
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.config.kind = ProviderKind::Auto;
            app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
            app.config.api_key.clear();
            let astra = |id: &str, efforts: &[&str]| Model {
                id: id.into(),
                supported_parameters: vec!["reasoning_effort".into()],
                reasoning_efforts: efforts.iter().map(|level| level.to_string()).collect(),
                ..Default::default()
            };
            for id in ["gpt-6.3-astra", "gpt-6.3-astra-900k"] {
                app.config.model = id.into();
                app.models.catalog = vec![astra(id, &["low", "medium", "high", "persistent"])];
                assert!(app.models.options.reasoning_effort.is_none(), "persistent is off by default");
                assert!(levels(&app).contains(&("persistent", "Persistent")), "{id}");
                app.reasoning.anchor = Some(Rectangle::default());
                let _ = update(&mut app, Action::Pick("persistent"));
                assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("persistent"), "{id}");
                assert_eq!(label(&app), "Persistent", "{id}");
                app.models.options.reasoning_effort = None;
                app.reasoning.anchor = None;
            }

            app.reasoning.anchor = Some(Rectangle::default());
            app.config.api_key = "explicit-key".into();
            assert_eq!(levels(&app), [("low", "Low"), ("medium", "Medium"), ("high", "High")]);
            let _ = update(&mut app, Action::Pick("persistent"));
            assert!(app.models.options.reasoning_effort.is_none());
            app.config.api_key.clear();

            app.config.model = "gpt-6.3-astra".into();
            app.models.catalog = vec![astra("gpt-6.3-astra", &["low", "medium", "high"])];
            assert!(!levels(&app).iter().any(|(id, _)| *id == "persistent"));
            app.reasoning.anchor = Some(Rectangle::default());
            let _ = update(&mut app, Action::Pick("persistent"));
            assert!(app.models.options.reasoning_effort.is_none());
            assert_eq!(levels(&app), [("low", "Low"), ("medium", "Medium"), ("high", "High")]);

            app.config.model = "gpt-5.4".into();
            app.models.catalog = vec![astra("gpt-5.4", &["low", "medium", "high", "persistent"])];
            assert!(!levels(&app).iter().any(|(id, _)| *id == "persistent"));
            let _ = update(&mut app, Action::Pick("persistent"));
            assert!(app.models.options.reasoning_effort.is_none());

            for (kind, base_url) in [
                (ProviderKind::CliProxyApi, "https://chatgpt.com/backend-api/codex"),
                (ProviderKind::Auto, "https://example.test/v1"),
            ] {
                app.config.kind = kind;
                app.config.base_url = base_url.into();
                app.config.model = "gpt-6.3-astra".into();
                app.models.catalog = vec![astra("gpt-6.3-astra", &["low", "medium", "high", "persistent"])];
                let choices = levels(&app);
                assert!(choices.contains(&("low", "Low")), "{kind:?} keeps ordinary efforts");
                assert!(!choices.iter().any(|(id, _)| *id == "persistent"), "{kind:?} at {base_url}");
                let _ = update(&mut app, Action::Pick("persistent"));
                assert!(app.models.options.reasoning_effort.is_none(), "{kind:?} at {base_url}");
            }
        });
    }
}
