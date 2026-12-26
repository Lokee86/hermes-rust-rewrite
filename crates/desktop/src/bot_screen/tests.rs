use super::*;
use iced_core::{clipboard, mouse, renderer::Headless};

const INSIDE: Point = Point::new(100.0, 100.0);
const OUTSIDE: Point = Point::new(100.0, 175.0);
const EPOCH: u64 = 7;

type SendMouse<'a> = dyn FnMut(&mut Mercury, mouse::Event, Point) -> Vec<Vec<u8>> + 'a;

fn with_controlled_screen(test: impl FnOnce(&mut Mercury, &mut SendMouse<'_>)) {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let home = app.library.as_ref().unwrap().root().join("screen-fixture");
        let (input, writes) = mpsc::channel();
        let state = &mut app.bot_screen;
        state.seen = Some((
            home.clone(),
            Snapshot {
                status: Status {
                    supported: true,
                    installed: true,
                    running: true,
                    ..Default::default()
                },
                lease: Lease {
                    holder: lease::HUMAN.into(),
                    viewer_id: Some(state.viewer.clone()),
                    epoch: EPOCH,
                    ..Default::default()
                },
                thumbnail: None,
            },
        ));
        state.live = Some(Live {
            name: "screen-fixture".into(),
            home,
            generation: 0,
            frame: None,
            input: Some(Input(input)),
            lost: None,
            buttons: 0,
            at: (0, 0),
        });

        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
            iced::Font::DEFAULT,
            16.into(),
            None,
        ))
        .unwrap();
        let handle = image::Handle::from_rgba(100, 50, vec![255; 100 * 50 * 4]);
        // The 2:1 frame is centered in a square, leaving space below the image.
        let mut ui = iced_runtime::UserInterface::build(
            screen(handle, 100, 50, true, false),
            Size::new(200.0, 200.0),
            iced_runtime::user_interface::Cache::new(),
            &mut renderer,
        );
        let mut send_mouse = |app: &mut Mercury, event, at| {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[iced::Event::Mouse(event)],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            for message in messages {
                let Message::BotScreen(action) = message else {
                    panic!("the screen emitted an unrelated message");
                };
                let _ = update(app, action);
            }
            writes
                .try_iter()
                .map(|write| match write {
                    ScreenWrite::Input { epoch, bytes } => {
                        assert_eq!(epoch, EPOCH);
                        bytes
                    }
                    #[cfg(unix)]
                    ScreenWrite::Refresh(_) => panic!("no socket is connected"),
                })
                .collect()
        };
        test(&mut app, &mut send_mouse);
    });
}

#[tokio::test]
async fn queued_screen_controls_stay_with_the_pane_and_takeover_that_requested_them() {
    use iced::futures::StreamExt;
    use iced_runtime::task::into_stream;

    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, _boot) = Mercury::new();
    let home = app.library.as_ref().unwrap().root().join("queue-fixture");
    let _ = update(&mut app, Action::OpenLive("fixture".into(), home.clone()));
    let generation = app.bot_screen.live.as_ref().unwrap().generation;
    let first = lease::acquire(&home, "first", "initial").unwrap();
    let force = Action::Control(
        generation,
        Control::HandBack {
            epoch: first.epoch,
            force: true,
        },
    );
    let mut queued = into_stream(update(&mut app, force)).unwrap();

    // Poll the desktop worker only after another viewer took over.
    lease::release(&home, "first", false).unwrap();
    let second = lease::acquire(&home, "second", "replacement").unwrap();
    let Some(iced_runtime::Action::Output(Message::BotScreen(Action::Leased(
        at,
        viewer,
        Ok(current),
    )))) = queued.next().await
    else {
        panic!("expected the current lease");
    };
    assert_eq!(at, home);
    assert_eq!(viewer, app.bot_screen.viewer());
    assert!(current.held_by("second"));
    assert_eq!(current.epoch, second.epoch);
    assert!(lease::get(&home).held_by("second"));

    let _ = update(&mut app, Action::Reconnect);
    let stale = Action::Control(
        generation,
        Control::HandBack {
            epoch: second.epoch,
            force: true,
        },
    );
    assert!(into_stream(update(&mut app, stale)).is_none());
    let take = Action::Control(generation, Control::TakeOver);
    assert!(into_stream(update(&mut app, take)).is_none());
}

fn moved(at: Point) -> mouse::Event {
    mouse::Event::CursorMoved { position: at }
}

#[test]
fn a_screen_drag_ends_at_the_image_edge_before_release_and_reentry() {
    with_controlled_screen(|app, send_mouse| {
        for (button, bit) in [
            (mouse::Button::Left, 1),
            (mouse::Button::Middle, 2),
            (mouse::Button::Right, 4),
        ] {
            assert!(send_mouse(app, moved(OUTSIDE), OUTSIDE).is_empty());
            assert_eq!(
                send_mouse(app, moved(INSIDE), INSIDE),
                [rfb::pointer(0, 50, 25).to_vec()]
            );
            assert_eq!(
                send_mouse(app, mouse::Event::ButtonPressed(button), INSIDE),
                [rfb::pointer(bit, 50, 25).to_vec()]
            );
            assert_eq!(
                send_mouse(app, moved(OUTSIDE), OUTSIDE),
                [rfb::pointer(0, 50, 25).to_vec()],
                "leaving the image ends the drag"
            );
            assert!(send_mouse(app, mouse::Event::ButtonReleased(button), OUTSIDE).is_empty());
            assert_eq!(
                send_mouse(app, moved(INSIDE), INSIDE),
                [rfb::pointer(0, 50, 25).to_vec()],
                "reentering after release must not resume the drag"
            );
        }
    });
}

#[test]
fn an_ordinary_screen_click_releases_once_and_leaving_sends_nothing_more() {
    with_controlled_screen(|app, send_mouse| {
        assert_eq!(
            send_mouse(app, moved(INSIDE), INSIDE),
            [rfb::pointer(0, 50, 25).to_vec()]
        );
        assert_eq!(
            send_mouse(
                app,
                mouse::Event::ButtonPressed(mouse::Button::Left),
                INSIDE
            ),
            [rfb::pointer(1, 50, 25).to_vec()]
        );
        assert_eq!(
            send_mouse(
                app,
                mouse::Event::ButtonReleased(mouse::Button::Left),
                INSIDE
            ),
            [rfb::pointer(0, 50, 25).to_vec()]
        );
        assert!(send_mouse(app, moved(OUTSIDE), OUTSIDE).is_empty());
        assert_eq!(
            send_mouse(app, moved(INSIDE), INSIDE),
            [rfb::pointer(0, 50, 25).to_vec()]
        );
    });
}

#[test]
fn ending_a_screen_drag_after_control_changes_does_not_send_or_change_the_lease() {
    with_controlled_screen(|app, send_mouse| {
        assert_eq!(
            send_mouse(app, moved(INSIDE), INSIDE),
            [rfb::pointer(0, 50, 25).to_vec()]
        );
        assert_eq!(
            send_mouse(
                app,
                mouse::Event::ButtonPressed(mouse::Button::Left),
                INSIDE
            ),
            [rfb::pointer(1, 50, 25).to_vec()]
        );
        let other = Lease {
            viewer_id: Some("another-viewer".into()),
            epoch: EPOCH + 1,
            ..app.bot_screen.seen.as_ref().unwrap().1.lease.clone()
        };
        app.bot_screen.seen.as_mut().unwrap().1.lease = other.clone();
        assert!(send_mouse(app, moved(OUTSIDE), OUTSIDE).is_empty());
        assert_eq!(app.bot_screen.live.as_ref().unwrap().buttons, 0);
        assert_eq!(app.bot_screen.seen.as_ref().unwrap().1.lease, other);
    });
}
