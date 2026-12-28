use super::*;
use accesskit::{Node, NodeId, Rect, Role, TreeId};
use iced::futures::StreamExt;
use iced_runtime::{Action, task, window::Action as Window};

#[test]
fn only_hidden_windows_can_be_subclassed() {
    assert_eq!(install_while_hidden(0, || 42), Some(42));
    for visible in [1, -1] {
        let installed: Option<()> = install_while_hidden(visible, || panic!("visible HWND"));
        assert!(installed.is_none());
    }
}

struct Headless;
impl raw_window_handle::HasWindowHandle for Headless {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::Unavailable)
    }
}
impl raw_window_handle::HasDisplayHandle for Headless {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::Unavailable)
    }
}

#[tokio::test]
async fn install_before_showing_the_window_even_without_a_display() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (id, task) = open(window::Settings::default(), Some, |_| None);
    let mut stream = task::into_stream(task).unwrap();
    let Some(Action::Window(Window::Open(w, settings, reply))) = stream.next().await else {
        panic!("expected open")
    };
    assert_eq!(w, id);
    assert!(!settings.visible);
    reply.send(id).unwrap();
    let Some(Action::Window(Window::Run(w, install))) = stream.next().await else {
        panic!("missing reader install")
    };
    assert_eq!(w, id);
    install(&Headless);
    simulate_reader();
    // AT-SPI needs no display handle. Native subclasses require a real view.
    assert_eq!(active(id), cfg!(target_os = "linux"));
    assert!(
        matches!(stream.next().await, Some(Action::Window(Window::SetMode(w, window::Mode::Windowed))) if w == id)
    );
    assert!(matches!(stream.next().await, Some(Action::Output(Some(w))) if w == id));
    close();
    assert!(!active(id));
}

#[test]
fn only_the_installed_window_receives_focus_and_screen_bounds() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = crate::Mercury::new();
        let id = app.webview.window.unwrap();
        let other = window::Id::unique();
        let (wake, _observe) = Wake::subscribe(id, |_| ());
        let (tx, rx) = std::sync::mpsc::channel();
        SESSION.set(Some(Session {
            id,
            wake,
            send: Box::new(move |change| {
                tx.send(change).unwrap();
                None
            }),
        }));
        assert!(!active(id));
        simulate_reader();
        assert!(active(id));
        assert!(!active(other));
        assert!(task::into_stream(app.read_surface::<()>(id)).is_some());
        app.webview.window = Some(other);
        assert!(task::into_stream(app.read_surface::<()>(id)).is_none());
        focus(other, true);
        focus(id, false);
        let root = NodeId(1);
        let mut node = Node::new(Role::Window);
        node.set_bounds(Rect::new(2., 3., 402., 303.));
        let tree = TreeUpdate {
            nodes: vec![(root, node)],
            tree: None,
            tree_id: TreeId::ROOT,
            focus: root,
        };
        let pos = iced::Point::new(-50., 120.);
        present(other, tree.clone(), pos, 12);
        present(id, tree, pos, 13);
        assert!(matches!(rx.try_recv(), Ok(Change::Focus(false))));
        let Ok(Change::Tree(tree, bounds, 13)) = rx.try_recv() else {
            panic!("wrong window or revision")
        };
        assert_eq!(tree.focus, root);
        assert_eq!(bounds, Some(Rect::new(-48., 123., 352., 423.)));
        assert!(rx.try_recv().is_err());
        #[cfg(target_os = "linux")]
        {
            use accesskit::DeactivationHandler;
            let token = connection();
            SESSION.with_borrow_mut(|slot| slot.as_mut().unwrap().wake.deactivate_accessibility());
            assert!(!active(id));
            assert_ne!(connection(), token);
        }
        close();
    });
}
