//! iced rich text has no text operation. Share only the spans actually rendered, never the source
//! Markdown, hidden reasoning or link destinations. The original widget still handles links.
use iced::{
    Element, Fill, Length, Rectangle, Renderer, Size, Theme,
    advanced::{
        Layout, Widget, layout, mouse, renderer,
        widget::{Operation, Tree},
    },
};

pub(crate) struct Reply {
    key: u64,
    next: std::cell::Cell<usize>,
}

impl Reply {
    pub(crate) fn new(chat: Option<&str>, turn: usize, entry: usize) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        (chat, turn, entry).hash(&mut hasher);
        Self {
            key: hasher.finish(),
            next: std::cell::Cell::new(0),
        }
    }

    pub(crate) fn caption<'a, M: 'a>(
        &self,
        content: Element<'a, M>,
        kind: Option<&'static str>,
        text: impl FnOnce() -> String,
    ) -> Element<'a, M> {
        if !super::native::reading() {
            return content;
        }
        let id = kind.map(iced::advanced::widget::Id::new);
        let value = text();
        let block = self.next.get();
        self.next.set(block + 1);
        let key = super::surface::Block(self.key, block);
        iced::widget::stack![
            content,
            Element::new(Marker(move |op: &mut dyn Operation, bounds| {
                let mut identity = key;
                op.custom(None, bounds, &mut identity);
                op.text(id.as_ref(), bounds, &value);
            }))
        ]
        .into()
    }
}

// The first layer of the main view answers a reader operation before it
// reaches the inputs. No draft is copied into a delayed query or during a
// normal draw, focus change or scroll operation.
pub(crate) fn fields<'a, M: 'a>(values: impl Fn() -> (f32, super::Fields) + 'a) -> Element<'a, M> {
    use super::surface::Capture;
    Element::new(Marker(move |op: &mut dyn Operation, bounds| {
        if !super::native::reading() {
            return;
        }
        let mut request = Capture::Ask;
        op.custom(None, bounds, &mut request);
        if matches!(request, Capture::Requested) {
            let (scale, fields) = values();
            op.custom(None, bounds, &mut Capture::Ready(scale, fields));
        }
    }))
}

struct Marker<F>(F);

impl<M, F: Fn(&mut dyn Operation, Rectangle)> Widget<M, Theme, Renderer> for Marker<F> {
    fn size(&self) -> Size<Length> {
        Size::new(Fill, Fill)
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Fill, Fill)
    }

    fn draw(
        &self,
        _: &Tree,
        _: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }

    fn operate(&mut self, _: &mut Tree, layout: Layout<'_>, _: &Renderer, op: &mut dyn Operation) {
        (self.0)(op, layout.bounds());
    }
}
