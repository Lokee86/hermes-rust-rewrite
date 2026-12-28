//! AccessKit owns the platform protocol. All native handles stay on the iced window thread.
use accesskit::{ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
use iced::{Task, window};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

#[cfg(target_os = "macos")]
use accesskit_macos::SubclassingAdapter as Adapter;
#[cfg(target_os = "windows")]
use accesskit_windows::SubclassingAdapter as Adapter;
#[cfg(target_os = "linux")]
use nexaccess_unix::Adapter;

// The event subscription and AT-SPI callbacks may run off the main window thread.
// Windows and macOS keep an activated adapter for the window's lifetime.
// Only AT-SPI notifies us of deactivation before that window closes.
static READING: AtomicBool = AtomicBool::new(false);
// Window queries belong to a reader connection. Only a completed widget
// pass belongs to a particular screen revision: streaming changes it often.
static CONNECTION: AtomicU64 = AtomicU64::new(0);
static REVISION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn reading() -> bool {
    READING.load(Ordering::Acquire)
}

#[cfg(test)]
pub(crate) fn simulate_reader() {
    Wake::subscribe(window::Id::unique(), |_| ())
        .0
        .request_initial_tree();
}

#[derive(Clone)]
struct Wake {
    initial: async_channel::Sender<()>,
    refresh: async_channel::Sender<Task<()>>,
}

impl Wake {
    fn subscribe<M: Send + 'static>(id: window::Id, read: fn(window::Id) -> M) -> (Self, Task<M>) {
        use iced::futures::StreamExt;
        let (initial, activations) = async_channel::bounded(1);
        let (refresh, updates) = async_channel::bounded::<Task<()>>(1);
        // Only activation needs a message to request the first snapshot. Sending
        // a message for every refresh would rebuild and repaint every window.
        let activate = Task::run(activations, move |()| read(id));
        let latest = updates.clone();
        let changes = updates.then(move |first| {
            let latest = latest.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(32)).await;
                latest.try_recv().unwrap_or(first)
            }
        });
        let observe = Task::stream(changes).then(Task::discard);
        (Self { initial, refresh }, Task::batch([activate, observe]))
    }

    fn changed(&self, read: Task<()>) {
        // Keep only the most recent snapshot queued behind an in-flight read.
        let _ = self.refresh.force_send(read);
    }
}

impl ActivationHandler for Wake {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        READING.store(true, Ordering::Release);
        let _ = self.initial.try_send(());
        None
    }
}

#[cfg(target_os = "linux")]
impl accesskit::DeactivationHandler for Wake {
    fn deactivate_accessibility(&mut self) {
        disconnect();
    }
}

// The tree describes keyboard navigation. Never turn a reader request into a tool decision.
struct ReadOnly;
impl ActionHandler for ReadOnly {
    fn do_action(&mut self, _: ActionRequest) {}
}

#[cfg(target_os = "macos")]
use accesskit_macos::QueuedEvents;
#[cfg(target_os = "windows")]
use accesskit_windows::QueuedEvents;
#[cfg(target_os = "linux")]
type QueuedEvents = ();

enum Change {
    Focus(bool),
    Tree(TreeUpdate, Option<accesskit::Rect>, u64),
}

struct Session {
    id: window::Id,
    send: Box<dyn FnMut(Change) -> Option<QueuedEvents>>,
    wake: Wake,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

// Win32 BOOL treats every nonzero value as true. Never construct AccessKit
// for a visible HWND, even temporarily.
#[cfg(any(target_os = "windows", test))]
fn install_while_hidden<T>(visible: i32, install: impl FnOnce() -> T) -> Option<T> {
    (visible == 0).then(install)
}

fn adapter(window: &dyn window::Window, wake: Wake) -> Option<Adapter> {
    #[cfg(target_os = "windows")]
    {
        let raw_window_handle::RawWindowHandle::Win32(handle) =
            window.window_handle().ok()?.as_raw()
        else {
            return None;
        };
        let hwnd = accesskit_windows::HWND(handle.hwnd.get() as *mut _);
        // AccessKit's SubclassingAdapter::new panics if the HWND is already visible.
        // Install before set_mode, and retain the adapter across subsequent shows.
        // SAFETY: window::run supplies the live main window on its owner thread.
        let visible =
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd.0) };
        install_while_hidden(visible, || Adapter::new(hwnd, wake, ReadOnly))
    }
    #[cfg(target_os = "macos")]
    {
        let raw_window_handle::RawWindowHandle::AppKit(handle) =
            window.window_handle().ok()?.as_raw()
        else {
            return None;
        };
        // SAFETY: iced passes the view on the main thread before it is shown. The adapter retains it.
        Some(unsafe { Adapter::new(handle.ns_view.as_ptr(), wake, ReadOnly) })
    }
    #[cfg(target_os = "linux")]
    {
        let _ = window;
        Some(Adapter::new(wake.clone(), ReadOnly, wake))
    }
}

pub(crate) fn open<M: Send + 'static>(
    settings: window::Settings,
    ready: fn(window::Id) -> M,
    read: fn(window::Id) -> M,
) -> (window::Id, Task<M>) {
    let (id, open) = window::open(window::Settings {
        visible: false,
        ..settings
    });
    let (wake, observe) = Wake::subscribe(id, read);
    let install = open.then(move |id| {
        let wake = wake.clone();
        window::run(id, move |w| {
            if let Some(mut adapter) = adapter(w, wake.clone()) {
                let send = Box::new(move |change| match change {
                    Change::Focus(focused) => {
                        #[cfg(target_os = "windows")]
                        {
                            // SubclassingAdapter handles native focus events.
                            let _ = focused;
                            None
                        }
                        #[cfg(target_os = "macos")]
                        {
                            adapter.update_view_focus_state(focused)
                        }
                        #[cfg(target_os = "linux")]
                        {
                            adapter.update_window_focus_state(focused);
                            None
                        }
                    }
                    Change::Tree(tree, bounds, revision) => {
                        let update = update_for_reader(revision, tree);
                        #[cfg(target_os = "linux")]
                        {
                            if let Some(rect) = bounds {
                                adapter.set_root_window_bounds(rect, rect);
                            }
                            adapter.update_if_active(update);
                            None
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            let _ = bounds;
                            adapter.update_if_active(update)
                        }
                    }
                });
                SESSION.set(Some(Session { id, send, wake }));
            }
        })
        .then(move |_| window::set_mode(id, window::Mode::Windowed).chain(Task::done(ready(id))))
    });
    (id, Task::batch([install, observe]))
}

pub(crate) fn close() {
    drop(SESSION.take());
    disconnect();
}

fn disconnect() {
    READING.store(false, Ordering::Release);
    CONNECTION.fetch_add(1, Ordering::AcqRel);
    REVISION.fetch_add(1, Ordering::AcqRel);
}

pub(super) fn connection() -> u64 {
    CONNECTION.load(Ordering::Acquire)
}

pub(super) fn connected(token: u64) -> bool {
    reading() && connection() == token
}

pub(crate) fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

pub(super) fn current(expected: u64) -> bool {
    reading() && revision() == expected
}

pub(crate) fn changed(read: impl FnOnce(window::Id) -> Task<()>) {
    REVISION.fetch_add(1, Ordering::AcqRel);
    if reading() {
        SESSION.with_borrow(|slot| {
            if let Some(session) = slot {
                session.wake.changed(read(session.id));
            }
        });
    }
}

pub(crate) fn active(id: window::Id) -> bool {
    SESSION.with_borrow(|slot| slot.as_ref().is_some_and(|s| s.id == id && reading()))
}

fn send(id: window::Id, change: Change) {
    let events = SESSION.with_borrow_mut(|slot| {
        let session = slot.as_mut().filter(|s| s.id == id)?;
        (session.send)(change)
    });
    // Raising events can re-enter the window procedure. Release the borrow first.
    #[cfg(not(target_os = "linux"))]
    if let Some(events) = events {
        events.raise();
    }
    #[cfg(target_os = "linux")]
    let _ = events;
}

pub(crate) fn focus(id: window::Id, focused: bool) {
    send(id, Change::Focus(focused));
}

// AT-SPI may reactivate between building a snapshot and acquiring the
// adapter's lock. Its pending adapter still requires a complete initial tree.
// The first node is always the Mercury window, with no field or chat data.
pub(crate) fn update_for_reader(
    revision: u64,
    mut tree: TreeUpdate,
) -> impl FnOnce() -> TreeUpdate {
    move || {
        if !current(revision) {
            tree.nodes.truncate(1);
            let (root, window) = &mut tree.nodes[0];
            window.clear_children();
            tree.focus = *root;
        }
        tree
    }
}

pub(super) fn present(id: window::Id, tree: TreeUpdate, origin: iced::Point, revision: u64) {
    let bounds = tree
        .nodes
        .first()
        .and_then(|(_, n)| n.bounds())
        .map(|rect| rect + accesskit::Vec2::new(origin.x as f64, origin.y as f64));
    send(id, Change::Tree(tree, bounds, revision));
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn initial_activation_bypasses_a_full_update_queue_and_its_debounce() {
    use iced::futures::{FutureExt, StreamExt};
    use iced_runtime::{Action, task, window::Action::GetScaleFactor};
    let id = window::Id::unique();
    let (wake, observe) = Wake::subscribe(id, |window| window);
    let mut requests = task::into_stream(observe).unwrap();
    let stale = window::Id::unique();
    wake.changed(window::scale_factor(stale).discard());
    assert!(requests.next().now_or_never().is_none());
    wake.changed(window::scale_factor(stale).discard());
    wake.changed(window::scale_factor(id).discard());
    wake.initial.try_send(()).unwrap();
    assert!(matches!(requests.next().now_or_never(), Some(Some(Action::Output(w))) if w == id));
    assert!(requests.next().now_or_never().is_none());

    // A burst produces one direct read of the current view, no second
    // application message (which would schedule a redraw on every window).
    tokio::time::advance(std::time::Duration::from_millis(32)).await;
    let request = tokio::time::timeout(std::time::Duration::from_millis(64), requests.next())
        .await
        .expect("refresh did not arrive after the debounce interval");
    let Some(Action::Window(GetScaleFactor(w, reply))) = request else {
        panic!("a refresh must query the window without dispatching a message");
    };
    assert_eq!(w, id);
    reply.send(1.5).unwrap();
    assert!(requests.next().now_or_never().is_none());
    tokio::time::advance(std::time::Duration::from_millis(64)).await;
    assert!(requests.next().now_or_never().is_none());
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn closing_or_reconnecting_cancels_queued_and_in_flight_reader_queries() {
    use iced::futures::{FutureExt, Stream, StreamExt};
    // Iced tasks may yield between actions even when the reply is ready.
    // Drive the stream through a complete refresh interval with a paused clock.
    async fn next(
        requests: &mut (impl Stream<Item = Action<window::Id>> + Unpin),
    ) -> Option<Action<window::Id>> {
        tokio::time::timeout(std::time::Duration::from_millis(64), requests.next())
            .await
            .ok()
            .map(|result| result.expect("reader stream ended"))
    }
    use iced_runtime::{Action, task, window::Action::GetScaleFactor};
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let id = window::Id::unique();
    let (mut wake, observe) = Wake::subscribe(id, |window| window);
    let mut requests = task::into_stream(observe).unwrap();
    let read = || super::read::<()>(id);
    wake.request_initial_tree();
    assert!(matches!(next(&mut requests).await, Some(Action::Output(w)) if w == id));
    for reconnect in [false, true] {
        wake.changed(read());
        assert!(requests.next().now_or_never().is_none());
        close();
        if reconnect {
            wake.request_initial_tree();
            assert!(matches!(next(&mut requests).await, Some(Action::Output(w)) if w == id));
        }
        assert!(
            next(&mut requests).await.is_none(),
            "cancelled refresh queried the scale"
        );
        if !reconnect {
            wake.request_initial_tree();
            assert!(matches!(next(&mut requests).await, Some(Action::Output(w)) if w == id));
        }
    }

    for cancel in [true, false] {
        wake.changed(read());
        assert!(requests.next().now_or_never().is_none());
        let Some(Action::Window(GetScaleFactor(w, reply))) = next(&mut requests).await else {
            panic!("missing scale query after activation");
        };
        assert_eq!(w, id);
        if cancel {
            close();
            wake.request_initial_tree();
            assert!(matches!(next(&mut requests).await, Some(Action::Output(w)) if w == id));
        } else {
            // Another chunk arrived while the window was answering. It must
            // not prevent reading a busy stream until the very last token.
            changed(|_| Task::none());
        }
        reply.send(1.5).unwrap();
        if cancel {
            assert!(
                next(&mut requests).await.is_none(),
                "an old read crossed a reconnect"
            );
            continue;
        }
        #[cfg(target_os = "linux")]
        {
            let Some(Action::Window(iced_runtime::window::Action::GetPosition(_, reply))) =
                next(&mut requests).await
            else {
                panic!("missing screen position for AT-SPI");
            };
            changed(|_| Task::none());
            reply.send(Some(iced::Point::ORIGIN)).unwrap();
        }
        assert!(matches!(next(&mut requests).await, Some(Action::Widget(_))));
        assert!(next(&mut requests).await.is_none());
    }
    close();
}
