//! Tab between settings fields, from the key press to the focused and scrolled widget.
use super::{Mercury, Message, Screen, interaction_tests::isolated_ui_test, settings};
use iced::{
    Rectangle, Size, Vector,
    advanced::{
        renderer::Headless,
        widget::{Id, Operation, operation::{Focusable, Outcome, Scrollable}},
    },
    event::Status,
    futures::{StreamExt, executor::block_on},
    keyboard::{self, Key, Location, Modifiers, key::{Code, Named, Physical}},
};
use iced_runtime::{UserInterface, user_interface::Cache};

type Ui<'a> = UserInterface<'a, Message, iced::Theme, iced::Renderer>;

fn tab(modifiers: Modifiers) -> keyboard::Event {
    let key = Key::Named(Named::Tab);
    keyboard::Event::KeyPressed {
        key: key.clone(), modified_key: key, physical_key: Physical::Code(Code::Tab),
        location: Location::Standard, modifiers, text: None, repeat: false,
    }
}

fn renderer() -> iced::Renderer {
    block_on(iced::Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia"))).unwrap()
}

fn open_provider_settings(app: &mut Mercury) {
    let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
    app.config.base_url = "https://api.example.com/v1".into();
    app.config.kind = Default::default();
    let _ = app.update(Message::SettingsView(settings::View::ApiKeys));
    assert_eq!(app.screen, Screen::Provider);
}

/// Run an operation the way the iced shell does, following each link of the chain.
fn run(ui: &mut Ui<'_>, renderer: &iced::Renderer, mut operation: Box<dyn Operation>) {
    loop {
        ui.operate(renderer, operation.as_mut());
        match operation.finish() {
            Outcome::Chain(next) => operation = next,
            _ => return,
        }
    }
}

/// Every field in a view, with the focused ones and how far each is scrolled out of its viewport.
#[derive(Default)]
struct Fields {
    focused: Vec<bool>,
    hidden: Vec<bool>,
    scrolled: Option<(Rectangle, Vector)>,
}

impl Operation for Fields {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) { operate(self); }
    fn focusable(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        self.focused.push(state.is_focused());
        self.hidden.push(self.scrolled.is_some_and(|(view, offset)| {
            bounds.y - offset.y < view.y || bounds.y + bounds.height - offset.y > view.y + view.height
        }));
    }
    fn scrollable(&mut self, _: Option<&Id>, bounds: Rectangle, _: Rectangle, offset: Vector, _: &mut dyn Scrollable) {
        self.scrolled = Some((bounds, offset));
    }
}

fn fields(ui: &mut Ui<'_>, renderer: &iced::Renderer) -> Fields {
    let mut fields = Fields::default();
    ui.operate(renderer, &mut fields);
    fields
}

/// Press Tab in the app and apply whatever it asks of the widgets.
fn press(app: &mut Mercury, modifiers: Modifiers) -> Option<Box<dyn Operation>> {
    let task = app.dispatch_keyboard(tab(modifiers), Status::Ignored, app.webview.window.unwrap());
    let mut stream = iced_runtime::task::into_stream(task)?;
    match block_on(stream.next()) {
        Some(iced_runtime::Action::Widget(operation)) => Some(operation),
        _ => None,
    }
}

#[test]
fn tab_walks_the_settings_fields_wraps_and_reveals_them() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        open_provider_settings(&mut app);
        let forward: Vec<_> = (0..8).map(|_| press(&mut app, Modifiers::empty()).expect("Tab moves focus")).collect();
        let back: Vec<_> = (0..8).map(|_| press(&mut app, Modifiers::SHIFT).expect("Shift+Tab moves focus")).collect();
        let mut renderer = renderer();
        // Short enough that the form does not fit.
        let mut ui = UserInterface::build(app.view(), Size::new(900.0, 360.0), Cache::new(), &mut renderer);
        let start = fields(&mut ui, &renderer);
        let count = start.focused.len();
        assert!((3..8).contains(&count), "the endpoint form shows its fields: {count}");
        assert!(!start.focused.contains(&true));
        assert!(start.hidden.contains(&true), "the window has to scroll to show the whole form");

        let check = |ui: &mut Ui<'_>, expected: usize, step: usize| {
            let now = fields(ui, &renderer);
            let focused: Vec<_> = (0..count).filter(|index| now.focused[*index]).collect();
            assert_eq!(focused, [expected], "step {step}");
            assert!(!now.hidden[expected], "field {expected} is scrolled into view");
        };
        let mut at = None;
        for (step, operation) in forward.into_iter().enumerate() {
            run(&mut ui, &renderer, operation);
            let expected = at.map_or(0, |index| (index + 1) % count);
            check(&mut ui, expected, step);
            at = Some(expected);
        }
        for (step, operation) in back.into_iter().enumerate() {
            run(&mut ui, &renderer, operation);
            let expected = at.map_or(count - 1, |index| (index + count - 1) % count);
            check(&mut ui, expected, step);
            at = Some(expected);
        }
    });
}

/// Which field has focus after each press.
fn walk(app: &mut Mercury, modifiers: Modifiers, presses: usize) -> Vec<Vec<usize>> {
    let steps: Vec<_> = (0..presses).map(|_| press(app, modifiers).expect("Tab moves focus")).collect();
    let mut renderer = renderer();
    let mut ui = UserInterface::build(app.view(), Size::new(900.0, 700.0), Cache::new(), &mut renderer);
    steps.into_iter().map(|step| {
        run(&mut ui, &renderer, step);
        let now = fields(&mut ui, &renderer);
        (0..now.focused.len()).filter(|index| now.focused[*index]).collect()
    }).collect()
}

#[test]
fn a_running_turn_takes_its_read_only_fields_out_of_the_order_both_ways() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        open_provider_settings(&mut app);
        // The search box, then the endpoint's name, key and model.
        assert_eq!(walk(&mut app, Modifiers::empty(), 5), [[0], [1], [2], [3], [0]]);
        app.running = true;
        assert_eq!(walk(&mut app, Modifiers::empty(), 3), [[0], [0], [0]], "only search can be edited");
        assert_eq!(walk(&mut app, Modifiers::SHIFT, 3), [[0], [0], [0]]);
        app.running = false;
        assert_eq!(walk(&mut app, Modifiers::SHIFT, 5), [[3], [2], [1], [0], [3]], "the fields rejoin");

        // The other pages with fields that a turn locks.
        for view in [settings::View::CustomEndpoints, settings::View::Models] {
            app.running = false;
            let _ = app.update(Message::SettingsView(view));
            // Exercise optional settings controls as well as the default fields.
            app.config.kind = mercury_engine::ProviderKind::CliProxyApi;
            app.config.model = "fixture".into();
            app.models.catalog = vec![mercury_engine::models::Model {
                id: app.config.model.clone(),
                supported_parameters: vec!["temperature".into(), "max_tokens".into()],
                ..Default::default()
            }];
            let idle = walk(&mut app, Modifiers::empty(), 12).into_iter().collect::<std::collections::BTreeSet<_>>();
            app.running = true;
            let busy = walk(&mut app, Modifiers::empty(), 12).into_iter().collect::<std::collections::BTreeSet<_>>();
            assert!(idle.len() >= 4 && busy.len() == 1, "{idle:?} {busy:?}");
        }
    });
}

#[test]
fn a_field_that_becomes_read_only_while_focused_gives_the_focus_up() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        open_provider_settings(&mut app);
        let mut renderer = renderer();
        let size = Size::new(900.0, 700.0);
        let steps: Vec<_> = (0..2).map(|_| press(&mut app, Modifiers::empty()).unwrap()).collect();
        let next = press(&mut app, Modifiers::empty()).unwrap();
        let mut ui = UserInterface::build(app.view(), size, Cache::new(), &mut renderer);
        for step in steps { run(&mut ui, &renderer, step); }
        assert!(fields(&mut ui, &renderer).focused[1]);
        let cache = ui.into_cache();
        app.running = true;
        let mut ui = UserInterface::build(app.view(), size, cache, &mut renderer);
        run(&mut ui, &renderer, next);
        let now = fields(&mut ui, &renderer).focused;
        assert!(now[0] && !now[1..].contains(&true), "{now:?}");
    });
}

#[test]
fn shift_tab_starts_at_the_last_field_and_views_outside_settings_are_left_alone() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        open_provider_settings(&mut app);
        let mut renderer = renderer();
        let last = press(&mut app, Modifiers::SHIFT).unwrap();
        let mut ui = UserInterface::build(app.view(), Size::new(900.0, 700.0), Cache::new(), &mut renderer);
        run(&mut ui, &renderer, last);
        let now = fields(&mut ui, &renderer);
        assert_eq!(now.focused.iter().rposition(|focused| *focused), Some(now.focused.len() - 1));
        drop(ui);

        let first = press(&mut app, Modifiers::empty()).unwrap();
        let mut composer = UserInterface::build(app.composer_view(), Size::new(900.0, 180.0), Cache::new(), &mut renderer);
        run(&mut composer, &renderer, first);
        let now = fields(&mut composer, &renderer);
        assert!(!now.focused.is_empty() && !now.focused.contains(&true), "the composer is outside the page");
    });
}

#[test]
fn tab_belongs_to_the_page_only_when_nothing_covers_it() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        open_provider_settings(&mut app);
        let plain = tab(Modifiers::empty());
        let main = app.webview.window.unwrap();
        assert!(app.settings_tab(&plain, Status::Ignored, iced::window::Id::unique()).is_none(), "Tab from another window");
        assert!(app.settings_tab(&plain, Status::Ignored, main).is_some());
        assert!(app.settings_tab(&plain, Status::Captured, main).is_none(), "a widget already used the key");
        for modifiers in [Modifiers::CTRL, Modifiers::ALT, Modifiers::LOGO, Modifiers::CTRL | Modifiers::SHIFT] {
            assert!(app.settings_tab(&tab(modifiers), Status::Ignored, main).is_none(), "{modifiers:?}");
        }
        let covers: [fn(&mut Mercury, bool); 6] = [
            |app, open| app.models.picker = open,
            |app, open| app.onboarding.open = open,
            |app, open| app.tray.open = open,
            |app, open| app.usage_stats.dialog = open,
            |app, open| app.quick_entry.window = open.then(iced::window::Id::unique),
            |app, open| app.hud.on = open,
        ];
        for (index, cover) in covers.into_iter().enumerate() {
            cover(&mut app, true);
            assert!(app.settings_tab(&plain, Status::Ignored, main).is_none(), "cover {index}");
            cover(&mut app, false);
        }
        let home = app.library.as_ref().unwrap().root().join("bot");
        let _ = app.update(Message::BotScreen(crate::bot_screen::Action::OpenLive("bot".into(), home)));
        assert!(app.settings_tab(&plain, Status::Ignored, main).is_none(), "the bot's desktop gets the key");
        let _ = app.update(Message::BotScreen(crate::bot_screen::Action::CloseLive));
        assert!(app.settings_tab(&plain, Status::Ignored, main).is_some());
        let _ = app.update(Message::OpenCommands);
        assert!(app.settings_tab(&plain, Status::Ignored, main).is_none(), "the palette reads its own keys");
        let _ = app.update(Message::OpenCommands);
        for screen in [Screen::Chat, Screen::Terminal, Screen::Files] {
            app.screen = screen;
            assert!(app.settings_tab(&plain, Status::Ignored, main).is_none());
        }
        app.screen = Screen::Import;
        assert!(app.settings_tab(&plain, Status::Ignored, main).is_some());
    });
}
