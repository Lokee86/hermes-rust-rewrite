//! The read-only accessibility tree follows the main iced window's current keyboard surface.
mod native;
mod paragraph;
mod surface;
mod text;

#[cfg(test)]
pub(super) use native::simulate_reader;
pub(super) use paragraph::caption;
pub(super) use surface::{
    ADDING, APPROVAL, ATTACHMENT, FRONT, HEADING, IMAGE, MAIN, OPENING, RECOVERY, STATUS,
};

use iced::{Element, Fill, Task, advanced::widget, window};
pub(super) use native::{active, changed, close, focus, open, revision};
#[cfg(test)]
pub(super) use surface::Read;
pub(super) use surface::{Field, Fields};

/// Only the top dialog should be read. A stack also visits the obscured layers below it.
pub(super) fn foreground<'a, M: 'a>(view: Element<'a, M>) -> Element<'a, M> {
    iced::widget::container(view)
        .id(FRONT)
        .width(Fill)
        .height(Fill)
        .into()
}

// Check on dispatch. A queued read can be superseded while it waits for
// the coalescing timer or for the window to answer an earlier query.
fn while_current<T: Send + 'static>(revision: u64, task: Task<T>) -> Task<T> {
    Task::done(task).then(move |task| {
        if native::current(revision) {
            task
        } else {
            Task::none()
        }
    })
}

pub(super) fn read<M: Send + 'static>(id: window::Id, scale: f32, values: Fields) -> Task<M> {
    let revision = values.revision;
    let fields = std::sync::Arc::new(values);
    while_current(revision, window::scale_factor(id)).then(move |dpi| {
        let fields = fields.clone();
        #[cfg(target_os = "linux")]
        let origin = while_current(revision, window::position(id)).map(move |p| {
            let p = p.unwrap_or_default();
            iced::Point::new(p.x * dpi, p.y * dpi)
        });
        #[cfg(not(target_os = "linux"))]
        let origin = Task::done(iced::Point::ORIGIN);
        origin.then(move |origin| {
            while_current(
                revision,
                widget::operate(surface::Read::new(id, dpi * scale, origin, fields.clone())),
            )
            .discard()
        })
    })
}

/// Widget-local scroll and pointer focus changes need no Mercury message.
pub(super) fn viewport_changed(event: &iced::Event, status: iced::event::Status) -> bool {
    use iced::{Event, mouse, touch};
    if !native::reading() {
        return false;
    }
    // Iced captures moves during a scrollbar drag. Ignore ordinary pointer motion.
    if matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. })) {
        return status == iced::event::Status::Captured;
    }
    matches!(
        event,
        Event::Window(window::Event::Resized(_) | window::Event::Moved(_))
            | Event::Mouse(
                mouse::Event::WheelScrolled { .. }
                    | mouse::Event::ButtonPressed(_)
                    | mouse::Event::ButtonReleased(_)
            )
            | Event::Touch(
                touch::Event::FingerPressed { .. }
                    | touch::Event::FingerLifted { .. }
                    | touch::Event::FingerMoved { .. }
            )
    )
}
