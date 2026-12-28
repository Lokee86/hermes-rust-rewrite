//! The read-only accessibility tree follows the main iced window's current keyboard surface.
mod native;
mod paragraph;
mod surface;
mod text;

#[cfg(test)]
pub(super) use native::{simulate_reader, update_for_reader};
pub(super) use paragraph::{Reply, fields};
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

// Check on dispatch. Disconnects cancel every remaining window query.
// An incoming token must not cancel a read waiting on window geometry.
fn while_connected<T: Send + 'static>(connection: u64, task: Task<T>) -> Task<T> {
    Task::done(task).then(move |task| {
        if native::connected(connection) {
            task
        } else {
            Task::none()
        }
    })
}

#[cfg(any(test, target_os = "linux"))]
fn physical_origin(position: Option<iced::Point>, dpi: f32) -> iced::Point {
    let p = position.unwrap_or_default();
    iced::Point::new(p.x * dpi, p.y * dpi)
}

#[cfg(test)]
#[test]
fn screen_position_scales_on_both_axes() {
    use iced::Point;
    assert_eq!(
        physical_origin(Some(Point::new(-40., 6.)), 1.5),
        Point::new(-60., 9.)
    );
    assert_eq!(physical_origin(None, 1.5), Point::ORIGIN);
}

pub(super) fn read<M: Send + 'static>(id: window::Id) -> Task<M> {
    let connection = native::connection();
    while_connected(connection, window::scale_factor(id)).then(move |dpi| {
        #[cfg(target_os = "linux")]
        let origin =
            while_connected(connection, window::position(id)).map(move |p| physical_origin(p, dpi));
        #[cfg(not(target_os = "linux"))]
        let origin = Task::done(iced::Point::ORIGIN);
        origin.then(move |origin| {
            while_connected(
                connection,
                widget::operate(surface::Read::new(id, dpi, origin, None)),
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
