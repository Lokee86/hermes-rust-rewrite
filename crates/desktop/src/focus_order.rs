//! Tab and Shift+Tab between the text fields of a settings page. iced buttons take no keyboard focus,
//! so they are not part of the order.
use iced::{
    Rectangle, Task, Vector,
    advanced::widget::{
        Id, Operation, operate,
        operation::{self, Focusable, Outcome, Scrollable, scrollable::AbsoluteOffset},
    },
    widget::TextInput,
};

/// The page whose fields Tab walks. The sidebar, the composer and other windows stay outside it.
pub(super) const PAGE: &str = "mercury-settings-page";
/// Space kept between a revealed field and the edge of its scroll area.
const MARGIN: f32 = 24.0;
/// iced offers a field without an input handler for focus like any other, and shows no cursor in it.
/// This name is how both passes below tell it apart.
const READ_ONLY: &str = "mercury-read-only-field";

/// Give `field` its input handler, or take it out of the Tab order while it cannot be edited.
pub(super) fn editable<'a, M: Clone>(field: TextInput<'a, M>, on_input: Option<impl Fn(String) -> M + 'a>) -> TextInput<'a, M> {
    match on_input {
        Some(on_input) => field.on_input(on_input),
        None => field.id(READ_ONLY),
    }
}

fn read_only(id: Option<&Id>) -> bool { id == Some(&Id::new(READ_ONLY)) }

/// Focus the next or previous field of the page and scroll it into view.
pub(super) fn step<T: Send + 'static>(forward: bool) -> Task<T> {
    let find = Find { forward, focused: None, fields: Vec::new() };
    operate(operation::scope(Id::new(PAGE), operation::then(find, |target| Move { target, index: 0 })))
}

struct Find {
    forward: bool,
    focused: Option<usize>,
    fields: Vec<Rectangle>,
}

#[derive(Clone, Copy)]
struct Target {
    index: usize,
    bounds: Rectangle,
}

impl Find {
    /// The neighbour of the focused field, wrapping at both ends. With nothing focused, Tab starts
    /// at the first field and Shift+Tab at the last.
    fn target(&self) -> Option<Target> {
        let last = self.fields.len().checked_sub(1)?;
        let index = match (self.focused, self.forward) {
            (Some(index), true) if index < last => index + 1,
            (Some(index), false) if index > 0 => index - 1,
            (_, true) => 0,
            (_, false) => last,
        };
        Some(Target { index, bounds: self.fields[index] })
    }
}

impl Operation<Target> for Find {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Target>)) { operate(self); }

    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        if read_only(id) { return; }
        if state.is_focused() { self.focused = Some(self.fields.len()); }
        self.fields.push(bounds);
    }

    fn finish(&self) -> Outcome<Target> { self.target().map_or(Outcome::None, Outcome::Some) }
}

struct Move {
    target: Target,
    index: usize,
}

impl<T> Operation<T> for Move {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) { operate(self); }

    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        // Focused before it became read-only, so it still gives the focus up.
        if read_only(id) { state.unfocus(); return; }
        if self.index == self.target.index { state.focus(); } else { state.unfocus(); }
        self.index += 1;
    }

    fn scrollable(&mut self, _: Option<&Id>, bounds: Rectangle, content: Rectangle, offset: Vector, state: &mut dyn Scrollable) {
        if content.contains(self.target.bounds.center()) && let Some(y) = reveal(self.target.bounds, bounds, offset.y) {
            state.scroll_to(AbsoluteOffset { x: None, y: Some(y) });
        }
    }
}

/// The scroll offset that brings `field` inside `view`, or `None` when it already shows whole.
fn reveal(field: Rectangle, view: Rectangle, offset: f32) -> Option<f32> {
    let top = field.y - view.y;
    let bottom = top + field.height - view.height;
    if top < offset {
        Some((top - MARGIN).max(0.0))
    } else if bottom > offset {
        Some(bottom + MARGIN)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_scrolls_only_as_far_as_a_hidden_field_needs() {
        let view = Rectangle { x: 0.0, y: 100.0, width: 400.0, height: 200.0 };
        let field = |y: f32| Rectangle { x: 0.0, y, width: 400.0, height: 30.0 };
        for (y, offset, expected) in [
            (100.0, 0.0, None),
            (270.0, 0.0, None),
            (271.0, 0.0, Some(25.0)),
            (400.0, 0.0, Some(154.0)),
            (400.0, 154.0, None),
            (199.0, 100.0, Some(75.0)),
            (200.0, 100.0, None),
            (110.0, 100.0, Some(0.0)),
        ] {
            assert_eq!(reveal(field(y), view, offset), expected, "field at {y}, scrolled {offset}");
        }
    }
}
