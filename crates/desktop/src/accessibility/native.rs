//! AccessKit owns the platform protocol. All native handles stay on the iced window thread.
use accesskit::{ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
use iced::{Task, window};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, Ordering},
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
        READING.store(false, Ordering::Release);
    }
}

// The tree describes keyboard navigation. Never turn a reader request into a tool decision.
struct ReadOnly;
impl ActionHandler for ReadOnly {
    fn do_action(&mut self, _: ActionRequest) {}
}

struct Session {
    id: window::Id,
    adapter: Adapter,
    wake: Wake,
}

thread_local! {
    // All updates and widget operations run on the window thread. A scale or position
    // query may finish after a newer chat has reused the same input ID.
    static REVISION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

#[cfg(target_os = "windows")]
fn adapter(window: &dyn window::Window, wake: Wake) -> Option<Adapter> {
    let raw_window_handle::RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw()
    else {
        return None;
    };
    let hwnd = accesskit_windows::HWND(handle.hwnd.get() as *mut _);
    // AccessKit's SubclassingAdapter::new panics if the HWND is already visible.
    // Install before set_mode, and retain the adapter across subsequent shows.
    // SAFETY: window::run supplies the live main window on its owner thread.
    if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd.0) } != 0 {
        return None;
    }
    Some(Adapter::new(hwnd, wake, ReadOnly))
}

#[cfg(target_os = "macos")]
fn adapter(window: &dyn window::Window, wake: Wake) -> Option<Adapter> {
    let raw_window_handle::RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw()
    else {
        return None;
    };
    // SAFETY: iced passes the view on the main thread before it is shown. The adapter retains it.
    Some(unsafe { Adapter::new(handle.ns_view.as_ptr(), wake, ReadOnly) })
}

#[cfg(target_os = "linux")]
fn adapter(_: &dyn window::Window, wake: Wake) -> Option<Adapter> {
    Some(Adapter::new(wake.clone(), ReadOnly, wake))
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
            if let Some(adapter) = adapter(w, wake.clone()) {
                SESSION.set(Some(Session { id, adapter, wake }));
            }
        })
        .then(move |_| window::set_mode(id, window::Mode::Windowed).chain(Task::done(ready(id))))
    });
    (id, Task::batch([install, observe]))
}

pub(crate) fn close() {
    drop(SESSION.take());
    READING.store(false, Ordering::Release);
}

pub(crate) fn revision() -> u64 {
    REVISION.get()
}

pub(crate) fn changed(read: impl FnOnce(window::Id) -> Task<()>) {
    REVISION.set(revision().wrapping_add(1));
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

pub(crate) fn focus(id: window::Id, focused: bool) {
    #[cfg(target_os = "windows")]
    let _ = (id, focused); // SubclassingAdapter handles native focus events.
    #[cfg(target_os = "macos")]
    if let Some(events) = SESSION.with_borrow_mut(|slot| {
        slot.as_mut()
            .filter(|s| s.id == id)?
            .adapter
            .update_view_focus_state(focused)
    }) {
        events.raise();
    }
    #[cfg(target_os = "linux")]
    SESSION.with_borrow_mut(|slot| {
        if let Some(session) = slot.as_mut().filter(|s| s.id == id) {
            session.adapter.update_window_focus_state(focused);
        }
    });
}

pub(super) fn present(id: window::Id, tree: TreeUpdate, origin: iced::Point) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let _ = origin;
        let events = SESSION.with_borrow_mut(|slot| {
            slot.as_mut()
                .filter(|s| s.id == id)?
                .adapter
                .update_if_active(|| tree)
        });
        // Raising events can re-enter the window procedure. Release both mutable borrows first.
        if let Some(events) = events {
            events.raise();
        }
    }
    #[cfg(target_os = "linux")]
    SESSION.with_borrow_mut(|slot| {
        if let Some(session) = slot.as_mut().filter(|s| s.id == id) {
            if let Some(rect) = tree.nodes.first().and_then(|(_, n)| n.bounds()) {
                let rect = rect + accesskit::Vec2::new(origin.x as f64, origin.y as f64);
                session.adapter.set_root_window_bounds(rect, rect);
            }
            session.adapter.update_if_active(|| tree);
        }
    });
}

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

    // A burst produces one direct read of the latest snapshot, no second
    // application message (which would schedule a redraw on every window).
    tokio::time::advance(std::time::Duration::from_millis(32)).await;
    let Some(Action::Window(GetScaleFactor(w, reply))) = requests.next().await else {
        panic!("a refresh must query the window without dispatching a message");
    };
    assert_eq!(w, id);
    reply.send(1.5).unwrap();
    assert!(requests.next().now_or_never().is_none());
    tokio::time::advance(std::time::Duration::from_millis(64)).await;
    assert!(requests.next().now_or_never().is_none());
}
